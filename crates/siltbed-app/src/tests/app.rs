//! Integration tests for [`SiltbedApp`] against real `BoundDaemon` and fake UDS servers (§11.4):
//! - Unified `require_terminal` read guard across all 4 content reads + unreadable policy +
//!   mid-read invalidation + no 5-min extension on reads
//! - Denied presence -> real daemon DB completely unchanged, fake server receives zero mutations
//! - All operations end-to-end: review, memories, `memory_detail` (+ retry on head change),
//!   `event_context`, approve (including reconfirm), `batch_approve` (validation, every skip reason,
//!   mid-batch failure, mid-batch `OutcomeUnknown`), `edit_and_approve` (unchanged -> approve,
//!   changed -> edit, Duplicate honestly returned), dismiss, `dismiss_session`, archive,
//!   `dismiss_archive` (no guessed provider), revoke, restore, pin, unpin, `access_policy`, status
//! - `OutcomeUnknown` (EOF before headers, EOF mid-body, bad JSON, timeout) vs `DaemonUnavailable`
//!   / `NotInstalled`, with ZERO retries on mutations
//! - Connection status across all 5 states (`Connected`, `NotInstalled`, `DaemonUnavailable`,
//!   `ClientOutdated`, `DaemonOutdated` with zero shutdowns, plus spawn-if-absent)
//! - Prompt/error content-leakage checks & all 20 denial reasons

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
use siltbed_core::api::agent::{AgentArchiveRequest, AgentContext, AgentRememberRequest};
use siltbed_core::api::human::{
    AccessPolicy, HumanAccessSetRequest, HumanApproveRequest, HumanMemoriesRequest,
    HumanMemoryHistoryRequest, HumanOpenRequest, HumanReviewRequest, HumanReviewResponse,
    MemoryHistory, MemoryHistoryOutcome,
};
use siltbed_core::api::memory::{ApproveOutcome, PendingReviewItem, PinOutcome, RememberOutcome};
use siltbed_core::api::read::{MemoryDetail, VersionDetail, VersionMeta};
use siltbed_core::api::rpc::{
    BootstrapProjectSelector, EmptyRequest, ErrorBody, ErrorEnvelope, HelloResponse, OpenOutcome,
    RPC_VERSION, ShutdownRequest, ShutdownResponse,
};
use siltbed_core::ids::{MemoryId, VersionId};
use siltbed_core::model::{
    AgentAccessMode, AuthorKind, Category, HeadState, Lifecycle, Scope, Stance,
};
use siltbed_core::paths::SiltbedPaths;
use siltbed_core::trust::PromotionDenialReason;
use siltbed_daemon::{BoundDaemon, DaemonConfig, vendor_homes_from_home};
use siltbed_human_api::HumanClient;
use siltbed_rpc::routes;
use tokio::sync::{Notify, oneshot};

use crate::error::AppErrorKind;
use crate::gate::{PRESENCE_WINDOW_MS, PresenceOutcome};
use crate::sanitize::denial_reason_label;
use crate::tests::{MockClock, ScriptedPresence, short_temp_paths};
use crate::types::{
    ApproveInput, ApproveOutcomeView, ArchiveInput, ArchiveOutcomeView, BatchApproveInput,
    BatchApproveItemInput, BatchApproveItemStatus, BatchApproveSkipReason, BatchDismissOutcomeView,
    ConnectionState, DismissArchiveOutcomeView, DismissInput, DismissOutcomeView,
    DismissSessionInput, EditAndApproveInput, EditAndApproveOutcomeView, EventContextInput,
    EventContextOutcomeView, ExpectedMemoryStateInput, ExpectedSupersedeTargetInput, HeadStateView,
    ListMemoriesInput, MemoryCategoryView, MemoryDetailInput, MemoryDetailOutcomeView,
    MemoryDetailView, MemoryIdReasonInput, MemoryListStateInput, MemoryProjectFilterInput,
    MemoryStanceView, PendingReviewItemView, PinOutcomeView, RestoreOutcomeView,
    ReviewActionKindView, ReviewActorView, ReviewFilterInput, RevokeOutcomeView, UnpinOutcomeView,
};
use crate::{AppConfig, SiltbedApp};

fn expected_proposed(head_version_id: &str) -> ExpectedMemoryStateInput {
    ExpectedMemoryStateInput {
        head_version_id: head_version_id.into(),
        head_state: HeadStateView::Proposed,
        effective_version_id: None,
        archive_proposal_review_id: None,
        pinned: false,
        archived: false,
        superseded_by: None,
        supersede_target: None,
    }
}

fn expected_from_review(item: &PendingReviewItemView) -> ExpectedMemoryStateInput {
    ExpectedMemoryStateInput {
        head_version_id: item.head_version_id.clone(),
        head_state: item.head_state,
        effective_version_id: item.effective_version_id.clone(),
        archive_proposal_review_id: item
            .pending_archive_proposal
            .as_ref()
            .map(|p| p.review_id.clone()),
        pinned: item.pinned_at.is_some(),
        archived: false,
        superseded_by: None,
        supersede_target: item
            .pending_supersede
            .as_ref()
            .map(|t| ExpectedSupersedeTargetInput {
                memory_id: t.memory_id.clone(),
                head_version_id: t.head_version_id.clone(),
                effective_version_id: t.effective_version_id.clone(),
            }),
    }
}

fn expected_from_detail(detail: &MemoryDetailView) -> ExpectedMemoryStateInput {
    ExpectedMemoryStateInput {
        head_version_id: detail.head_version_id.clone(),
        head_state: detail.head_state,
        effective_version_id: detail.effective_version_id.clone(),
        archive_proposal_review_id: detail
            .pending_archive_proposal
            .as_ref()
            .map(|p| p.review_id.clone()),
        pinned: detail.pinned_at.is_some(),
        archived: detail.archived_at.is_some(),
        superseded_by: detail.superseded_by.clone(),
        supersede_target: detail
            .pending_supersede
            .as_ref()
            .map(|t| ExpectedSupersedeTargetInput {
                memory_id: t.memory_id.clone(),
                head_version_id: t.head_version_id.clone(),
                effective_version_id: t.effective_version_id.clone(),
            }),
    }
}

async fn live_expected_state(app: &SiltbedApp, memory_id: &str) -> ExpectedMemoryStateInput {
    let MemoryDetailOutcomeView::Found(det) = app
        .memory_detail(MemoryDetailInput {
            memory_id: memory_id.into(),
            version_id: None,
        })
        .await
        .unwrap()
    else {
        panic!("expected live detail for {memory_id}");
    };
    expected_from_detail(&det)
}

fn write_synthetic_claude_transcript(home: &Path, cwd: &str, session_id: &str, user_text: &str) {
    let proj_dir = home.join(".claude").join("projects").join("synth-proj");
    fs::create_dir_all(&proj_dir).unwrap();
    let line = serde_json::json!({
        "type": "user",
        "uuid": "u-app-1",
        "sessionId": session_id,
        "timestamp": "2026-12-26T01:00:00.000Z",
        "cwd": cwd,
        "message": { "role": "user", "content": user_text }
    });
    fs::write(
        proj_dir.join(format!("{session_id}.jsonl")),
        format!("{line}\n"),
    )
    .unwrap();
}

#[derive(Clone)]
struct MidReadState {
    access_fails: Arc<AtomicBool>,
    memories_hits: Arc<AtomicUsize>,
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

#[derive(Clone)]
struct DriftState {
    open_calls: Arc<AtomicUsize>,
    hist_calls: Arc<AtomicUsize>,
}

fn start_real_daemon(
    paths: &SiltbedPaths,
    fake_home: Option<&Path>,
    clock_ms: i64,
) -> (oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
    let mut cfg = DaemonConfig::new(paths.clone()).with_clock(Arc::new(move || clock_ms));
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

fn agent_remember_req(
    cwd: &str,
    session_id: &str,
    title: &str,
    body: &str,
    quote: Option<&str>,
) -> AgentRememberRequest {
    AgentRememberRequest {
        context: AgentContext {
            provider: "claude_code".into(),
            native_session_id: Some(session_id.into()),
            t3_thread_id: None,
            cwd: Some(cwd.into()),
            git_remote: None,
            git_common_dir: None,
            git_branch: Some("main".into()),
        },
        scope: Scope::Project,
        project: BootstrapProjectSelector::Current,
        lifecycle: Lifecycle::Durable,
        topic_key: None,
        memory_id: None,
        expected_version: None,
        supersedes_memory_id: None,
        category: Category::Decision,
        stance: Stance::Affirmed,
        title: title.into(),
        body: body.into(),
        reason: "synthetic reason".into(),
        quote: quote.map(str::to_owned),
        refs: Vec::new(),
        confidence: 1.0,
        valid_from: None,
        valid_to: None,
        expires_at: None,
        idempotency_key: None,
    }
}

#[tokio::test]
async fn require_terminal_blocks_all_content_reads_and_mid_read_invalidation_and_unreadable_policy()
{
    let (tmp, paths) = short_temp_paths("sbapp-rt");
    let fake_home = tmp.path().join("home");
    let cwd = "/work/rt-proj";
    let sess = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    write_synthetic_claude_transcript(
        &fake_home,
        cwd,
        sess,
        "Please keep all configuration files deterministic.",
    );

    // Daemon clock is after transcript timestamp (2026-12-26T01:00:00Z = 1_798_246_800_000 ms).
    let (tx, server) = start_real_daemon(&paths, Some(&fake_home), 1_798_246_900_000);
    let human_raw = HumanClient::new(paths.clone());
    let agent = AgentClient::new(paths.clone());
    let _ = human_raw.scan().await.unwrap();

    let RememberOutcome::Written { state, .. } = agent
        .remember(&agent_remember_req(
            cwd,
            sess,
            "Deterministic configs",
            "Keep configuration deterministic.",
            None,
        ))
        .await
        .unwrap()
    else {
        panic!("expected Written");
    };
    let mid = state.memory_id.as_str().to_string();

    // Enable `require_terminal = true`.
    human_raw
        .access_set(&HumanAccessSetRequest {
            agent_mode: None,
            require_terminal: Some(true),
        })
        .await
        .unwrap();

    let clock = Arc::new(MockClock::new(100_000));
    let presence = Arc::new(ScriptedPresence::always(PresenceOutcome::Verified));
    let app = SiltbedApp::with_clock(
        AppConfig::new(paths.clone(), false),
        presence.clone(),
        clock.clone(),
    );

    // Metadata reads still work while unverified.
    let policy = app.access_policy().await.unwrap();
    assert!(policy.require_terminal);
    let _ = app.daemon_status().await.unwrap();

    // Fetch anchor event_id once verified, then end verification to test all 4 reads blocked!
    app.verify_presence().await.unwrap();
    let detail_ok = app
        .memory_detail(MemoryDetailInput {
            memory_id: mid.clone(),
            version_id: None,
        })
        .await
        .unwrap();
    let MemoryDetailOutcomeView::Found(detail_view) = detail_ok else {
        panic!("expected memory detail");
    };
    let anchor_event_id = detail_view
        .anchor
        .as_ref()
        .expect("expected anchor from scanned Claude transcript")
        .event_id
        .clone();

    // Reads do NOT extend the 5-minute window!
    let exp_before = app.presence_status().expires_at;
    clock.advance(200_000);
    let _ = app
        .list_pending_reviews(ReviewFilterInput::default())
        .await
        .unwrap();
    let _ = app
        .list_memories(ListMemoriesInput {
            state: MemoryListStateInput::Proposed,
            project: MemoryProjectFilterInput::All,
            limit: None,
            cursor: None,
        })
        .await
        .unwrap();
    let evt_ok = app
        .event_context(EventContextInput {
            event_id: anchor_event_id.clone(),
            session_id: None,
            before: 5,
            after: 5,
            text_from: 0,
        })
        .await
        .unwrap();
    assert!(matches!(evt_ok, EventContextOutcomeView::Found(_)));
    assert_eq!(
        app.presence_status().expires_at,
        exp_before,
        "content reads must NOT extend the 5-minute window"
    );

    // End verification (or expire): ALL 4 content-bearing reads must fail with PresenceRequired!
    app.end_verification();
    assert_eq!(
        app.list_pending_reviews(ReviewFilterInput::default())
            .await
            .unwrap_err()
            .kind,
        AppErrorKind::PresenceRequired
    );
    assert_eq!(
        app.list_memories(ListMemoriesInput {
            state: MemoryListStateInput::Proposed,
            project: MemoryProjectFilterInput::All,
            limit: None,
            cursor: None,
        })
        .await
        .unwrap_err()
        .kind,
        AppErrorKind::PresenceRequired
    );
    assert_eq!(
        app.memory_detail(MemoryDetailInput {
            memory_id: mid.clone(),
            version_id: None,
        })
        .await
        .unwrap_err()
        .kind,
        AppErrorKind::PresenceRequired
    );
    assert_eq!(
        app.event_context(EventContextInput {
            event_id: anchor_event_id.clone(),
            session_id: None,
            before: 5,
            after: 5,
            text_from: 0,
        })
        .await
        .unwrap_err()
        .kind,
        AppErrorKind::PresenceRequired
    );

    let _ = tx.send(());
    server.await.unwrap();

    // Mid-read expiration / manual end + unreadable access policy against fake server.
    let (_tmp2, paths2) = short_temp_paths("sbapp-rt2");
    fs::create_dir_all(paths2.run_dir()).unwrap();
    let sock2 = paths2.validated_daemon_socket().unwrap();
    let listener = tokio::net::UnixListener::bind(&sock2).unwrap();

    let st = MidReadState {
        access_fails: Arc::new(AtomicBool::new(false)),
        memories_hits: Arc::new(AtomicUsize::new(0)),
        entered: Arc::new(Notify::new()),
        release: Arc::new(Notify::new()),
    };
    let router = Router::new()
        .route(
            routes::HELLO,
            get(|| async {
                Json(HelloResponse {
                    service: "fake".into(),
                    version: "0.1.0".into(),
                    rpc_version: RPC_VERSION,
                    store_schema_version: 5,
                    sqlite_version: "3.51.3".into(),
                    pid: 1,
                })
            }),
        )
        .route(
            routes::HUMAN_ACCESS,
            post(
                |State(s): State<MidReadState>, Json(_): Json<EmptyRequest>| async move {
                    if s.access_fails.load(Ordering::SeqCst) {
                        return (
                            StatusCode::NOT_FOUND,
                            Json(ErrorEnvelope {
                                error: ErrorBody {
                                    code: routes::error_codes::NOT_FOUND.into(),
                                    message: "route not found".into(),
                                },
                            }),
                        )
                            .into_response();
                    }
                    Json(AccessPolicy {
                        agent_mode: AgentAccessMode::Full,
                        require_terminal: true,
                        updated_at: 1,
                    })
                    .into_response()
                },
            ),
        )
        .route(
            routes::HUMAN_MEMORIES,
            post(
                |State(s): State<MidReadState>, Json(_): Json<HumanMemoriesRequest>| async move {
                    s.memories_hits.fetch_add(1, Ordering::SeqCst);
                    s.entered.notify_waiters();
                    s.release.notified().await;
                    Json(siltbed_core::api::human::HumanMemoriesResponse {
                        items: Vec::new(),
                        total: 0,
                        next_cursor: None,
                    })
                },
            ),
        )
        .with_state(st.clone());

    let (tx2, rx2) = oneshot::channel::<()>();
    let srv2 = tokio::spawn(async move {
        let _ = axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                let _ = rx2.await;
            })
            .await;
    });

    let clock2 = Arc::new(MockClock::new(200_000));
    let app2 = Arc::new(SiltbedApp::with_clock(
        AppConfig::new(paths2, false),
        Arc::new(ScriptedPresence::always(PresenceOutcome::Verified)),
        clock2.clone(),
    ));

    // Unreadable access policy -> RouteNotFound, ZERO hits to `/v1/human/memories`!
    st.access_fails.store(true, Ordering::SeqCst);
    let err = app2
        .list_memories(ListMemoriesInput {
            state: MemoryListStateInput::Effective,
            project: MemoryProjectFilterInput::All,
            limit: None,
            cursor: None,
        })
        .await
        .unwrap_err();
    assert_eq!(err.kind, AppErrorKind::RouteNotFound);
    assert_eq!(st.memories_hits.load(Ordering::SeqCst), 0);

    // Mid-read expiration: start read while verified, expire clock before response arrives ->
    // post-check discards response and returns PresenceRequired!
    st.access_fails.store(false, Ordering::SeqCst);
    app2.verify_presence().await.unwrap();
    let app2_clone = app2.clone();
    let read_task = tokio::spawn(async move {
        app2_clone
            .list_memories(ListMemoriesInput {
                state: MemoryListStateInput::Effective,
                project: MemoryProjectFilterInput::All,
                limit: None,
                cursor: None,
            })
            .await
    });
    st.entered.notified().await;
    clock2.advance(PRESENCE_WINDOW_MS); // expires mid-read!
    st.release.notify_waiters();
    assert_eq!(
        read_task.await.unwrap().unwrap_err().kind,
        AppErrorKind::PresenceRequired
    );

    let _ = tx2.send(());
    srv2.await.unwrap();
}

#[tokio::test]
async fn denied_presence_causes_zero_real_db_writes_zero_fake_mutations_and_no_text_leaks() {
    let (_tmp, paths) = short_temp_paths("sbapp-deny");
    let cwd = "/work/deny-proj";
    let (tx, server) = start_real_daemon(&paths, None, 10_000);
    let agent = AgentClient::new(paths.clone());
    let human_raw = HumanClient::new(paths.clone());

    let RememberOutcome::Written { state, .. } = agent
        .remember(&agent_remember_req(
            cwd,
            "s-deny",
            "Stored\u{200B}Title",
            "Stored body text",
            None,
        ))
        .await
        .unwrap()
    else {
        panic!("expected Written");
    };
    let rev = human_raw
        .review(&HumanReviewRequest::default())
        .await
        .unwrap();
    let hash_hex = siltbed_core::api::encode_hex32(&rev.items[0].head_content_hash);
    let mid = state.memory_id.as_str().to_string();
    let vid = state.version_id.as_str().to_string();
    let seq_before = human_raw.status().await.unwrap().store.latest_seq;

    let caller_title_canary = "CALLER_TITLE_CANARY_9911";
    let caller_body_canary = "CALLER_BODY_CANARY_8822";
    let caller_reason_canary = "CALLER_REASON_CANARY_7733";

    for (outcome, expected_kind) in [
        (PresenceOutcome::Cancelled, AppErrorKind::PresenceCancelled),
        (
            PresenceOutcome::Unavailable,
            AppErrorKind::PresenceUnavailable,
        ),
    ] {
        let presence = Arc::new(ScriptedPresence::always(outcome));
        let app = SiltbedApp::with_clock(
            AppConfig::new(paths.clone(), false),
            presence.clone(),
            Arc::new(MockClock::new(20_000)),
        );

        let e1 = app
            .approve(ApproveInput {
                memory_id: mid.clone(),
                version_id: vid.clone(),
                content_hash: hash_hex.clone(),
                expected_state: expected_proposed(&vid),
                supersede_decision: None,
                reason: Some(caller_reason_canary.into()),
            })
            .await
            .unwrap_err();
        let e2 = app
            .edit_and_approve(EditAndApproveInput {
                memory_id: mid.clone(),
                expected_version: vid.clone(),
                expected_content_hash: hash_hex.clone(),
                expected_state: expected_proposed(&vid),
                category: MemoryCategoryView::Fact,
                stance: MemoryStanceView::Affirmed,
                title: caller_title_canary.into(),
                body: caller_body_canary.into(),
                reason: caller_reason_canary.into(),
                supersede_decision: None,
            })
            .await
            .unwrap_err();
        let e3 = app
            .dismiss(DismissInput {
                memory_id: mid.clone(),
                version_id: vid.clone(),
                expected_state: expected_proposed(&vid),
                reason: Some(caller_reason_canary.into()),
            })
            .await
            .unwrap_err();
        let e4 = app
            .dismiss_session(DismissSessionInput {
                provider: "claude_code".into(),
                native_session_id: "s-deny".into(),
                reason: Some(caller_reason_canary.into()),
            })
            .await
            .unwrap_err();
        let e5 = app
            .archive(ArchiveInput {
                memory_id: mid.clone(),
                expected_version: None,
                expected_state: expected_proposed(&vid),
                reason: caller_reason_canary.into(),
            })
            .await
            .unwrap_err();
        let e6 = app
            .dismiss_archive(MemoryIdReasonInput {
                memory_id: mid.clone(),
                expected_state: expected_proposed(&vid),
                reason: Some(caller_reason_canary.into()),
            })
            .await
            .unwrap_err();
        let e7 = app
            .revoke(MemoryIdReasonInput {
                memory_id: mid.clone(),
                expected_state: expected_proposed(&vid),
                reason: Some(caller_reason_canary.into()),
            })
            .await
            .unwrap_err();
        let e8 = app
            .restore(MemoryIdReasonInput {
                memory_id: mid.clone(),
                expected_state: expected_proposed(&vid),
                reason: Some(caller_reason_canary.into()),
            })
            .await
            .unwrap_err();
        let e9 = app
            .pin(MemoryIdReasonInput {
                memory_id: mid.clone(),
                expected_state: expected_proposed(&vid),
                reason: Some(caller_reason_canary.into()),
            })
            .await
            .unwrap_err();
        let e10 = app
            .unpin(MemoryIdReasonInput {
                memory_id: mid.clone(),
                expected_state: expected_proposed(&vid),
                reason: Some(caller_reason_canary.into()),
            })
            .await
            .unwrap_err();
        let e11 = app
            .batch_approve(BatchApproveInput {
                items: vec![BatchApproveItemInput {
                    memory_id: mid.clone(),
                    version_id: vid.clone(),
                    content_hash: hash_hex.clone(),
                    expected_state: expected_proposed(&vid),
                }],
                reason: Some(caller_reason_canary.into()),
            })
            .await
            .unwrap_err();

        for err in [&e1, &e2, &e3, &e4, &e5, &e6, &e7, &e8, &e9, &e10, &e11] {
            assert_eq!(err.kind, expected_kind);
            let json = serde_json::to_string(err).unwrap();
            assert!(!json.contains(caller_title_canary));
            assert!(!json.contains(caller_body_canary));
            assert!(!json.contains(caller_reason_canary));
            assert!(!json.contains("Stored body text"));
        }

        for prompt in presence.prompts() {
            assert!(
                !prompt.contains(caller_title_canary)
                    && !prompt.contains(caller_body_canary)
                    && !prompt.contains(caller_reason_canary)
                    && !prompt.contains("Stored body text")
                    && !prompt.contains('\n')
                    && !prompt.contains('\u{200B}'),
                "prompt leaked forbidden text or invisible char: {prompt:?}"
            );
        }
    }

    // Also verify that when `require_terminal = true` and unverified, even the STORED title is
    // never fetched or shown in the OS prompt!
    human_raw
        .access_set(&HumanAccessSetRequest {
            agent_mode: None,
            require_terminal: Some(true),
        })
        .await
        .unwrap();
    let rt_presence = Arc::new(ScriptedPresence::always(PresenceOutcome::Cancelled));
    let rt_app = SiltbedApp::with_clock(
        AppConfig::new(paths.clone(), false),
        rt_presence.clone(),
        Arc::new(MockClock::new(25_000)),
    );
    assert_eq!(
        rt_app
            .approve(ApproveInput {
                memory_id: mid.clone(),
                version_id: vid.clone(),
                content_hash: hash_hex.clone(),
                expected_state: expected_proposed(&vid),
                supersede_decision: None,
                reason: Some(caller_reason_canary.into()),
            })
            .await
            .unwrap_err()
            .kind,
        AppErrorKind::PresenceCancelled
    );
    assert_eq!(rt_presence.prompts().len(), 1);
    assert!(
        !rt_presence.prompts()[0].contains("Stored") && !rt_presence.prompts()[0].contains("Title"),
        "when require_terminal=true and unverified, prompt must not reveal stored title: {:?}",
        rt_presence.prompts()[0]
    );
    human_raw
        .access_set(&HumanAccessSetRequest {
            agent_mode: None,
            require_terminal: Some(false),
        })
        .await
        .unwrap();

    // Real daemon store had ZERO changes!
    assert_eq!(
        human_raw.status().await.unwrap().store.latest_seq,
        seq_before
    );

    // Fake server: assert ZERO mutation HTTP requests ever arrived when presence fails!
    let (_tmp2, paths2) = short_temp_paths("sbapp-deny2");
    fs::create_dir_all(paths2.run_dir()).unwrap();
    let sock2 = paths2.validated_daemon_socket().unwrap();
    let listener = tokio::net::UnixListener::bind(&sock2).unwrap();
    let mutation_hits = Arc::new(AtomicUsize::new(0));
    let mh = Arc::clone(&mutation_hits);
    let count_mut = move || {
        let mh = Arc::clone(&mh);
        async move {
            mh.fetch_add(1, Ordering::SeqCst);
            StatusCode::OK
        }
    };
    let app_router = Router::new()
        .route(
            routes::HELLO,
            get(|| async {
                Json(HelloResponse {
                    service: "fake".into(),
                    version: "0.1.0".into(),
                    rpc_version: RPC_VERSION,
                    store_schema_version: 5,
                    sqlite_version: "3.51.3".into(),
                    pid: 1,
                })
            }),
        )
        .route(
            routes::HUMAN_ACCESS,
            post(|| async {
                Json(AccessPolicy {
                    agent_mode: AgentAccessMode::Full,
                    require_terminal: true,
                    updated_at: 1,
                })
            }),
        )
        .route(routes::HUMAN_APPROVE, post(count_mut.clone()))
        .route(routes::HUMAN_EDIT, post(count_mut.clone()))
        .route(routes::HUMAN_DISMISS, post(count_mut.clone()))
        .route(routes::HUMAN_DISMISS_SESSION, post(count_mut.clone()))
        .route(routes::HUMAN_ARCHIVE, post(count_mut.clone()))
        .route(routes::HUMAN_DISMISS_ARCHIVE, post(count_mut.clone()))
        .route(routes::HUMAN_REVOKE, post(count_mut.clone()))
        .route(routes::HUMAN_RESTORE, post(count_mut.clone()))
        .route(routes::HUMAN_PIN, post(count_mut.clone()))
        .route(routes::HUMAN_UNPIN, post(count_mut));
    let (tx3, rx3) = oneshot::channel::<()>();
    let srv3 = tokio::spawn(async move {
        let _ = axum::serve(listener, app_router)
            .with_graceful_shutdown(async move {
                let _ = rx3.await;
            })
            .await;
    });

    let fake_app = SiltbedApp::with_clock(
        AppConfig::new(paths2, false),
        Arc::new(ScriptedPresence::always(PresenceOutcome::Cancelled)),
        Arc::new(MockClock::new(1_000)),
    );
    assert_eq!(
        fake_app
            .approve(ApproveInput {
                memory_id: "m-1".into(),
                version_id: "v-1".into(),
                content_hash: "00".repeat(32),
                expected_state: expected_proposed("v-1"),
                supersede_decision: None,
                reason: None,
            })
            .await
            .unwrap_err()
            .kind,
        AppErrorKind::PresenceCancelled
    );
    assert_eq!(
        fake_app
            .pin(MemoryIdReasonInput {
                memory_id: "m-1".into(),
                expected_state: expected_proposed("v-1"),
                reason: None,
            })
            .await
            .unwrap_err()
            .kind,
        AppErrorKind::PresenceCancelled
    );
    assert_eq!(
        mutation_hits.load(Ordering::SeqCst),
        0,
        "fake server must receive ZERO mutation requests when presence check fails"
    );

    let _ = tx3.send(());
    srv3.await.unwrap();
    let _ = tx.send(());
    server.await.unwrap();
}

#[tokio::test]
async fn real_daemon_operations_edit_and_approve_sanitization_and_all_denial_labels() {
    // Verify every single PromotionDenialReason has a non-empty Chinese label.
    for reason in [
        PromotionDenialReason::GlobalScopeRequiresApproval,
        PromotionDenialReason::ExistingEffectiveProtected,
        PromotionDenialReason::MemoryPinned,
        PromotionDenialReason::VersionRevokedByHuman,
        PromotionDenialReason::PendingSupersedeRequiresApproval,
        PromotionDenialReason::RejectedStanceForbidden,
        PromotionDenialReason::EvidenceNotMatched,
        PromotionDenialReason::NonHumanAuthor,
        PromotionDenialReason::MissingQuote,
        PromotionDenialReason::ContainsInvisibleChars,
        PromotionDenialReason::QuoteTooShort,
        PromotionDenialReason::BodyDoesNotMatchQuote,
        PromotionDenialReason::MissingEventText,
        PromotionDenialReason::QuoteNotFoundInEvent,
        PromotionDenialReason::TooManyQuoteOccurrences,
        PromotionDenialReason::QuoteOverlapsPastedSpan,
        PromotionDenialReason::QuoteInsideQuotedContext,
        PromotionDenialReason::QuoteNotFullSentence,
        PromotionDenialReason::QuestionSentenceForbidden,
        PromotionDenialReason::MissingPersistentIntent,
        PromotionDenialReason::BackgroundReflection,
    ] {
        assert_ne!(denial_reason_label(reason), "");
    }

    let (_tmp, paths) = short_temp_paths("sbapp-ops");
    let cwd = "/work/ops-proj";
    let (tx, server) = start_real_daemon(&paths, None, 10_000);
    let agent = AgentClient::new(paths.clone());

    let app = SiltbedApp::with_clock(
        AppConfig::new(paths.clone(), false),
        Arc::new(ScriptedPresence::always(PresenceOutcome::Verified)),
        Arc::new(MockClock::new(10_000)),
    );

    // 1. Seed a memory containing an invisible char in body -> `hidden_chars: true` in review & detail!
    let RememberOutcome::Written { state: s1, .. } = agent
        .remember(&agent_remember_req(
            cwd,
            "sess-ops",
            "Clean Title",
            "Body with\u{200B}invisible and\ttab\nnewline",
            None,
        ))
        .await
        .unwrap()
    else {
        panic!("expected Written");
    };
    let m1 = s1.memory_id.as_str().to_string();
    let v1 = s1.version_id.as_str().to_string();

    let reviews = app
        .list_pending_reviews(ReviewFilterInput::default())
        .await
        .unwrap();
    assert_eq!(reviews.items.len(), 1);
    let r1 = &reviews.items[0];
    assert!(r1.hidden_chars);
    assert!(!r1.head_body.contains('\u{200B}'));
    assert_eq!(r1.head_provider.as_deref(), Some("claude_code"));
    assert_eq!(r1.head_native_session_id.as_deref(), Some("sess-ops"));

    // 2. `edit_and_approve` with UNCHANGED fields -> routes to plain `approve` (no new version)!
    let unchanged = app
        .edit_and_approve(EditAndApproveInput {
            memory_id: m1.clone(),
            expected_version: v1.clone(),
            expected_content_hash: r1.head_content_hash.clone(),
            expected_state: expected_from_review(r1),
            category: MemoryCategoryView::Decision,
            stance: MemoryStanceView::Affirmed,
            title: "Clean Title".into(),
            body: "Body with\u{200B}invisible and\ttab\nnewline".into(),
            reason: "unchanged approval".into(),
            supersede_decision: None,
        })
        .await
        .unwrap();
    assert!(matches!(
        unchanged,
        EditAndApproveOutcomeView::ApprovedExisting { ref version_id, .. } if version_id == &v1
    ));

    // Confirm only 1 version exists.
    let MemoryDetailOutcomeView::Found(det1) = app
        .memory_detail(MemoryDetailInput {
            memory_id: m1.clone(),
            version_id: None,
        })
        .await
        .unwrap()
    else {
        panic!("expected detail");
    };
    assert_eq!(det1.versions_total, 1);

    // 3. `edit_and_approve` with CHANGED body -> routes to `edit` and creates v2!
    let edited = app
        .edit_and_approve(EditAndApproveInput {
            memory_id: m1.clone(),
            expected_version: v1.clone(),
            expected_content_hash: det1.version.content_hash.clone(),
            expected_state: expected_from_detail(&det1),
            category: MemoryCategoryView::Workflow,
            stance: MemoryStanceView::Affirmed,
            title: "Refined Title".into(),
            body: "Clean body text".into(),
            reason: "removed invisible char".into(),
            supersede_decision: None,
        })
        .await
        .unwrap();
    let v2 = match edited {
        EditAndApproveOutcomeView::Edited { state, .. } => state.version_id,
        other => panic!("expected Edited, got {other:?}"),
    };
    assert_ne!(v1, v2);

    // 4. Re-submitting identical edit against `v1` with current state hits `RememberOutcome::Duplicate` -> returned honestly!
    let dup_state = live_expected_state(&app, &m1).await;
    let dup = app
        .edit_and_approve(EditAndApproveInput {
            memory_id: m1.clone(),
            expected_version: v1.clone(),
            expected_content_hash: det1.version.content_hash.clone(),
            expected_state: dup_state,
            category: MemoryCategoryView::Workflow,
            stance: MemoryStanceView::Affirmed,
            title: "Refined Title".into(),
            body: "Clean body text".into(),
            reason: "duplicate attempt".into(),
            supersede_decision: None,
        })
        .await
        .unwrap();
    assert!(matches!(dup, EditAndApproveOutcomeView::Duplicate(ref st) if st.version_id == v2));

    // 5. Pin, unpin, agent propose_archive + dismiss_archive, revoke, approve, archive, restore.
    let st_before_pin = live_expected_state(&app, &m1).await;
    assert!(matches!(
        app.pin(MemoryIdReasonInput {
            memory_id: m1.clone(),
            expected_state: st_before_pin,
            reason: None,
        })
        .await
        .unwrap(),
        PinOutcomeView::Pinned { .. }
    ));
    let st_before_unpin = live_expected_state(&app, &m1).await;
    assert!(matches!(
        app.unpin(MemoryIdReasonInput {
            memory_id: m1.clone(),
            expected_state: st_before_unpin,
            reason: None,
        })
        .await
        .unwrap(),
        UnpinOutcomeView::Unpinned { .. }
    ));

    // Agent proposes archive -> verify history action has `actor: Agent` and no guessed provider!
    let _ = agent
        .archive(&AgentArchiveRequest {
            context: AgentContext {
                provider: "codex".into(),
                native_session_id: Some("sess-other".into()),
                t3_thread_id: None,
                cwd: Some(cwd.into()),
                git_remote: None,
                git_common_dir: None,
                git_branch: None,
            },
            memory_id: MemoryId::from_raw(&m1),
            expected_version: Some(VersionId::from_raw(&v2)),
            reason: "agent proposes archive".into(),
        })
        .await
        .unwrap();
    let MemoryDetailOutcomeView::Found(det_arch) = app
        .memory_detail(MemoryDetailInput {
            memory_id: m1.clone(),
            version_id: None,
        })
        .await
        .unwrap()
    else {
        panic!("expected detail");
    };
    assert_eq!(
        det_arch.actions[0].action,
        ReviewActionKindView::ProposeArchive
    );
    assert_eq!(det_arch.actions[0].actor, ReviewActorView::Agent);
    assert!(det_arch.pending_archive_proposal.is_some());

    assert!(matches!(
        app.dismiss_archive(MemoryIdReasonInput {
            memory_id: m1.clone(),
            expected_state: expected_from_detail(&det_arch),
            reason: Some("keep it".into()),
        })
        .await
        .unwrap(),
        DismissArchiveOutcomeView::Dismissed { .. }
    ));

    let st_before_revoke = live_expected_state(&app, &m1).await;
    assert!(matches!(
        app.revoke(MemoryIdReasonInput {
            memory_id: m1.clone(),
            expected_state: st_before_revoke,
            reason: None,
        })
        .await
        .unwrap(),
        RevokeOutcomeView::Revoked { .. }
    ));
    let st_before_reapprove = live_expected_state(&app, &m1).await;
    assert!(matches!(
        app.approve(ApproveInput {
            memory_id: m1.clone(),
            version_id: v2.clone(),
            content_hash: det_arch.version.content_hash.clone(),
            expected_state: st_before_reapprove,
            supersede_decision: None,
            reason: None,
        })
        .await
        .unwrap(),
        ApproveOutcomeView::Approved { .. }
    ));
    let st_before_archive = live_expected_state(&app, &m1).await;
    assert!(matches!(
        app.archive(ArchiveInput {
            memory_id: m1.clone(),
            expected_version: Some(v2),
            expected_state: st_before_archive,
            reason: "done".into(),
        })
        .await
        .unwrap(),
        ArchiveOutcomeView::Archived { .. }
    ));
    let st_before_restore = live_expected_state(&app, &m1).await;
    assert!(matches!(
        app.restore(MemoryIdReasonInput {
            memory_id: m1.clone(),
            expected_state: st_before_restore,
            reason: None,
        })
        .await
        .unwrap(),
        RestoreOutcomeView::Restored { .. }
    ));

    // 6. Dismiss single & dismiss_session.
    let RememberOutcome::Written { state: s2, .. } = agent
        .remember(&agent_remember_req(cwd, "sess-dis-1", "D1", "B1", None))
        .await
        .unwrap()
    else {
        panic!("expected Written");
    };
    let st_s2 = live_expected_state(&app, s2.memory_id.as_str()).await;
    assert!(matches!(
        app.dismiss(DismissInput {
            memory_id: s2.memory_id.as_str().into(),
            version_id: s2.version_id.as_str().into(),
            expected_state: st_s2,
            reason: None,
        })
        .await
        .unwrap(),
        DismissOutcomeView::Dismissed { .. }
    ));
    let _ = agent
        .remember(&agent_remember_req(cwd, "sess-dis-2", "D2", "B2", None))
        .await
        .unwrap();
    assert!(matches!(
        app.dismiss_session(DismissSessionInput {
            provider: "claude_code".into(),
            native_session_id: "sess-dis-2".into(),
            reason: None,
        })
        .await
        .unwrap(),
        BatchDismissOutcomeView::Completed {
            dismissed_count: 1,
            ..
        }
    ));

    let _ = tx.send(());
    server.await.unwrap();
}

#[tokio::test]
async fn memory_detail_retries_once_when_head_changes_between_open_and_history() {
    let (_tmp, paths) = short_temp_paths("sbapp-retry");
    fs::create_dir_all(paths.run_dir()).unwrap();
    let sock = paths.validated_daemon_socket().unwrap();
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();

    let st = DriftState {
        open_calls: Arc::new(AtomicUsize::new(0)),
        hist_calls: Arc::new(AtomicUsize::new(0)),
    };

    let router = Router::new()
        .route(
            routes::HELLO,
            get(|| async {
                Json(HelloResponse {
                    service: "fake".into(),
                    version: "0.1.0".into(),
                    rpc_version: RPC_VERSION,
                    store_schema_version: 5,
                    sqlite_version: "3.51.3".into(),
                    pid: 1,
                })
            }),
        )
        .route(
            routes::HUMAN_ACCESS,
            post(|| async { Json(AccessPolicy::default_full()) }),
        )
        .route(
            routes::HUMAN_OPEN,
            post(
                |State(s): State<DriftState>, Json(_): Json<HumanOpenRequest>| async move {
                    let n = s.open_calls.fetch_add(1, Ordering::SeqCst);
                    let head_vid = if n == 0 { "v-1" } else { "v-2" };
                    Json(OpenOutcome::Memory(Box::new(MemoryDetail {
                        memory_id: MemoryId::from_raw("m-drift"),
                        scope: Scope::Global,
                        project_id: None,
                        lifecycle: Lifecycle::Durable,
                        topic_key: None,
                        head_version_id: VersionId::from_raw(head_vid),
                        head_state: HeadState::Proposed,
                        effective_version_id: None,
                        effective_basis: None,
                        superseded_by: None,
                        pinned_at: None,
                        archived_at: None,
                        version: VersionDetail {
                            meta: VersionMeta {
                                version_id: VersionId::from_raw(head_vid),
                                category: Category::Fact,
                                stance: Stance::Affirmed,
                                author_kind: AuthorKind::Agent,
                                recorded_at: if n == 0 { 100 } else { 200 },
                                valid_from: None,
                                valid_to: None,
                                expires_at: None,
                            },
                            content_hash: [1u8; 32],
                            title: format!("Title {head_vid}"),
                            body: "Body".into(),
                            reason: "Reason".into(),
                            refs: Vec::new(),
                            evidence: Vec::new(),
                        },
                        unverified: true,
                        other_versions: Vec::new(),
                        other_versions_total: 0,
                    })))
                },
            ),
        )
        .route(
            routes::HUMAN_MEMORY_HISTORY,
            post(
                |State(s): State<DriftState>, Json(_): Json<HumanMemoryHistoryRequest>| async move {
                    s.hist_calls.fetch_add(1, Ordering::SeqCst);
                    Json(MemoryHistoryOutcome::Found(MemoryHistory {
                        memory_id: MemoryId::from_raw("m-drift"),
                        head_version_id: VersionId::from_raw("v-2"),
                        versions: Vec::new(),
                        versions_total: 2,
                        actions: Vec::new(),
                        actions_total: 0,
                        anchor: None,
                        anchor_version_id: None,
                        pending_archive_proposal: None,
                        pending_supersede: None,
                    }))
                },
            ),
        )
        .with_state(st.clone());

    let (tx, rx) = oneshot::channel::<()>();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                let _ = rx.await;
            })
            .await;
    });

    let app = SiltbedApp::with_clock(
        AppConfig::new(paths, false),
        Arc::new(ScriptedPresence::always(PresenceOutcome::Verified)),
        Arc::new(MockClock::new(1_000)),
    );
    let MemoryDetailOutcomeView::Found(view) = app
        .memory_detail(MemoryDetailInput {
            memory_id: "m-drift".into(),
            version_id: None,
        })
        .await
        .unwrap()
    else {
        panic!("expected found");
    };
    assert_eq!(view.head_version_id, "v-2");
    assert_eq!(view.version.title, "Title v-2");
    assert_eq!(st.open_calls.load(Ordering::SeqCst), 2);
    assert_eq!(st.hist_calls.load(Ordering::SeqCst), 2);

    let _ = tx.send(());
    srv.await.unwrap();
}

#[tokio::test]
async fn batch_approve_validation_all_skip_reasons_mid_failure_and_stop_on_unknown() {
    let (_tmp, paths) = short_temp_paths("sbapp-batch");
    let cwd = "/work/batch-proj";
    let (tx, server) = start_real_daemon(&paths, None, 10_000);
    let agent = AgentClient::new(paths.clone());
    let human_raw = HumanClient::new(paths.clone());

    let presence = Arc::new(ScriptedPresence::always(PresenceOutcome::Verified));
    let app = SiltbedApp::with_clock(
        AppConfig::new(paths.clone(), false),
        presence.clone(),
        Arc::new(MockClock::new(10_000)),
    );

    // 1. Validation failures (0 items, 21 items, duplicate ID, bad hex) -> InvalidRequest, 0 prompts!
    assert_eq!(
        app.batch_approve(BatchApproveInput {
            items: vec![],
            reason: None,
        })
        .await
        .unwrap_err()
        .kind,
        AppErrorKind::InvalidRequest
    );
    let too_many: Vec<_> = (0..21)
        .map(|i| BatchApproveItemInput {
            memory_id: format!("m-{i}"),
            version_id: "v-1".into(),
            content_hash: "00".repeat(32),
            expected_state: expected_proposed("v-1"),
        })
        .collect();
    assert_eq!(
        app.batch_approve(BatchApproveInput {
            items: too_many,
            reason: None,
        })
        .await
        .unwrap_err()
        .kind,
        AppErrorKind::InvalidRequest
    );
    assert_eq!(
        app.batch_approve(BatchApproveInput {
            items: vec![
                BatchApproveItemInput {
                    memory_id: "m-dup".into(),
                    version_id: "v-1".into(),
                    content_hash: "00".repeat(32),
                    expected_state: expected_proposed("v-1"),
                },
                BatchApproveItemInput {
                    memory_id: "m-dup".into(),
                    version_id: "v-1".into(),
                    content_hash: "00".repeat(32),
                    expected_state: expected_proposed("v-1"),
                },
            ],
            reason: None,
        })
        .await
        .unwrap_err()
        .kind,
        AppErrorKind::InvalidRequest
    );
    assert_eq!(
        app.batch_approve(BatchApproveInput {
            items: vec![BatchApproveItemInput {
                memory_id: "m-bad".into(),
                version_id: "v-1".into(),
                content_hash: "not-hex".into(),
                expected_state: expected_proposed("v-1"),
            }],
            reason: None,
        })
        .await
        .unwrap_err()
        .kind,
        AppErrorKind::InvalidRequest
    );
    assert_eq!(presence.call_count(), 0);

    // 2. Seed all 7 real-daemon batch scenarios:
    //    (a) normal 1 -> Approved
    let RememberOutcome::Written { state: ok1, .. } = agent
        .remember(&agent_remember_req(cwd, "s1", "OK 1", "Body 1", None))
        .await
        .unwrap()
    else {
        panic!("ok1");
    };
    //    (b) already approved -> NotPending
    let RememberOutcome::Written { state: already, .. } = agent
        .remember(&agent_remember_req(cwd, "s1", "Already", "Body a", None))
        .await
        .unwrap()
    else {
        panic!("already");
    };
    //    (c) hash changed -> ContentChanged
    let RememberOutcome::Written { state: changed, .. } = agent
        .remember(&agent_remember_req(cwd, "s1", "Changed", "Body c", None))
        .await
        .unwrap()
    else {
        panic!("changed");
    };
    //    (d) update to existing effective memory -> UpdatesExistingMemory
    let RememberOutcome::Written {
        state: upd_base, ..
    } = agent
        .remember(&agent_remember_req(cwd, "s1", "Existing", "Body e1", None))
        .await
        .unwrap()
    else {
        panic!("upd_base");
    };
    //    (e) pending supersede -> HasPendingSupersede
    let RememberOutcome::Written {
        state: sup_target, ..
    } = agent
        .remember(&agent_remember_req(
            cwd,
            "s1",
            "Sup Target",
            "Body st",
            None,
        ))
        .await
        .unwrap()
    else {
        panic!("sup_target");
    };
    //    (f) archive proposal -> HasArchiveProposal
    let RememberOutcome::Written {
        state: arch_prop, ..
    } = agent
        .remember(&agent_remember_req(cwd, "s1", "Arch Prop", "Body ap", None))
        .await
        .unwrap()
    else {
        panic!("arch_prop");
    };
    //    (c2) version changed -> ContentChanged
    let RememberOutcome::Written {
        state: ver_changed, ..
    } = agent
        .remember(&agent_remember_req(
            cwd,
            "s1",
            "Ver Changed",
            "Body vc",
            None,
        ))
        .await
        .unwrap()
    else {
        panic!("ver_changed");
    };
    //    (g) normal 2 -> Approved
    let RememberOutcome::Written { state: ok2, .. } = agent
        .remember(&agent_remember_req(cwd, "s1", "OK 2", "Body 2", None))
        .await
        .unwrap()
    else {
        panic!("ok2");
    };

    // Approve `already`, `upd_base`, `sup_target`, `arch_prop` directly via HumanClient.
    let all_rev = human_raw
        .review(&HumanReviewRequest::default())
        .await
        .unwrap();
    let hash_of = |mid: &MemoryId| -> String {
        let item = all_rev.items.iter().find(|i| &i.memory_id == mid).unwrap();
        siltbed_core::api::encode_hex32(&item.head_content_hash)
    };
    let raw_hash_of = |mid: &MemoryId| -> [u8; 32] {
        all_rev
            .items
            .iter()
            .find(|i| &i.memory_id == mid)
            .unwrap()
            .head_content_hash
    };
    for st in [&already, &upd_base, &sup_target, &arch_prop] {
        assert!(matches!(
            human_raw
                .approve(&HumanApproveRequest {
                    memory_id: st.memory_id.clone(),
                    version_id: st.version_id.clone(),
                    content_hash: raw_hash_of(&st.memory_id),
                    supersede_decision: None,
                    reason: None,
                    expected_state: None,
                })
                .await
                .unwrap(),
            ApproveOutcome::Approved { .. }
        ));
    }

    // Create proposed update on `upd_base`.
    let mut upd_req = agent_remember_req(cwd, "s1", "Existing v2", "Body e2", None);
    upd_req.memory_id = Some(upd_base.memory_id.clone());
    upd_req.expected_version = Some(upd_base.version_id.clone());
    let RememberOutcome::Written { state: upd_v2, .. } = agent.remember(&upd_req).await.unwrap()
    else {
        panic!("upd_v2");
    };

    // Create pending supersede targeting `sup_target`.
    let mut sup_req = agent_remember_req(cwd, "s1", "Superseder", "Body sup", None);
    sup_req.supersedes_memory_id = Some(sup_target.memory_id.clone());
    let RememberOutcome::Written { state: sup_new, .. } = agent.remember(&sup_req).await.unwrap()
    else {
        panic!("sup_new");
    };

    // Create archive proposal on `arch_prop`.
    let _ = agent
        .archive(&AgentArchiveRequest {
            context: AgentContext {
                provider: "claude_code".into(),
                native_session_id: Some("s1".into()),
                t3_thread_id: None,
                cwd: Some(cwd.into()),
                git_remote: None,
                git_common_dir: None,
                git_branch: None,
            },
            memory_id: arch_prop.memory_id.clone(),
            expected_version: Some(arch_prop.version_id.clone()),
            reason: "obsolete".into(),
        })
        .await
        .unwrap();

    // Refresh hashes for newly created proposals.
    let rev2 = human_raw
        .review(&HumanReviewRequest::default())
        .await
        .unwrap();
    let hash2 = |mid: &MemoryId| -> String {
        let item = rev2.items.iter().find(|i| &i.memory_id == mid).unwrap();
        siltbed_core::api::encode_hex32(&item.head_content_hash)
    };

    // The prompt names the version being acted on, not the effective one it would replace.
    let cancelling = Arc::new(ScriptedPresence::always(PresenceOutcome::Cancelled));
    let cancelling_app = SiltbedApp::with_clock(
        AppConfig::new(paths.clone(), false),
        cancelling.clone(),
        Arc::new(MockClock::new(10_000)),
    );
    assert_eq!(
        cancelling_app
            .approve(ApproveInput {
                memory_id: upd_v2.memory_id.as_str().into(),
                version_id: upd_v2.version_id.as_str().into(),
                content_hash: hash2(&upd_v2.memory_id),
                expected_state: expected_proposed(upd_v2.version_id.as_str()),
                supersede_decision: None,
                reason: None,
            })
            .await
            .unwrap_err()
            .kind,
        AppErrorKind::PresenceCancelled
    );
    assert!(cancelling.prompts()[0].contains("Existing v2"));

    let batch_res = app
        .batch_approve(BatchApproveInput {
            items: vec![
                BatchApproveItemInput {
                    memory_id: ok1.memory_id.as_str().into(),
                    version_id: ok1.version_id.as_str().into(),
                    content_hash: hash_of(&ok1.memory_id),
                    expected_state: expected_proposed(ok1.version_id.as_str()),
                },
                BatchApproveItemInput {
                    memory_id: already.memory_id.as_str().into(),
                    version_id: already.version_id.as_str().into(),
                    content_hash: hash_of(&already.memory_id),
                    expected_state: expected_proposed(already.version_id.as_str()),
                },
                BatchApproveItemInput {
                    memory_id: changed.memory_id.as_str().into(),
                    version_id: changed.version_id.as_str().into(),
                    content_hash: "ff".repeat(32), // stale hash -> ContentChanged!
                    expected_state: expected_proposed(changed.version_id.as_str()),
                },
                BatchApproveItemInput {
                    memory_id: ver_changed.memory_id.as_str().into(),
                    version_id: "v-stale-version".into(), // stale version_id -> ContentChanged!
                    content_hash: hash_of(&ver_changed.memory_id),
                    expected_state: expected_proposed("v-stale-version"),
                },
                BatchApproveItemInput {
                    memory_id: upd_v2.memory_id.as_str().into(),
                    version_id: upd_v2.version_id.as_str().into(),
                    content_hash: hash2(&upd_v2.memory_id),
                    expected_state: expected_proposed(upd_v2.version_id.as_str()),
                },
                BatchApproveItemInput {
                    memory_id: sup_new.memory_id.as_str().into(),
                    version_id: sup_new.version_id.as_str().into(),
                    content_hash: hash2(&sup_new.memory_id),
                    expected_state: expected_proposed(sup_new.version_id.as_str()),
                },
                BatchApproveItemInput {
                    memory_id: arch_prop.memory_id.as_str().into(),
                    version_id: arch_prop.version_id.as_str().into(),
                    content_hash: hash2(&arch_prop.memory_id),
                    expected_state: expected_proposed(arch_prop.version_id.as_str()),
                },
                BatchApproveItemInput {
                    memory_id: ok2.memory_id.as_str().into(),
                    version_id: ok2.version_id.as_str().into(),
                    content_hash: hash_of(&ok2.memory_id),
                    expected_state: expected_proposed(ok2.version_id.as_str()),
                },
            ],
            reason: Some("batch ok".into()),
        })
        .await
        .unwrap();

    assert_eq!(
        presence.call_count(),
        1,
        "batch approve must prompt only ONCE"
    );
    assert!(!batch_res.stopped_on_unknown);
    assert_eq!(batch_res.results.len(), 8);
    assert!(matches!(
        batch_res.results[0].result,
        BatchApproveItemStatus::Approved { .. }
    ));
    assert!(matches!(
        batch_res.results[1].result,
        BatchApproveItemStatus::Skipped {
            reason: BatchApproveSkipReason::NotPending,
            ..
        }
    ));
    assert!(matches!(
        batch_res.results[2].result,
        BatchApproveItemStatus::Skipped {
            reason: BatchApproveSkipReason::ContentChanged,
            ..
        }
    ));
    assert!(matches!(
        batch_res.results[3].result,
        BatchApproveItemStatus::Skipped {
            reason: BatchApproveSkipReason::ContentChanged,
            ..
        }
    ));
    assert!(matches!(
        batch_res.results[4].result,
        BatchApproveItemStatus::Skipped {
            reason: BatchApproveSkipReason::UpdatesExistingMemory,
            ..
        }
    ));
    assert!(matches!(
        batch_res.results[5].result,
        BatchApproveItemStatus::Skipped {
            reason: BatchApproveSkipReason::HasPendingSupersede,
            ..
        }
    ));
    assert!(matches!(
        batch_res.results[6].result,
        BatchApproveItemStatus::Skipped {
            reason: BatchApproveSkipReason::HasArchiveProposal,
            ..
        }
    ));
    assert!(matches!(
        batch_res.results[7].result,
        BatchApproveItemStatus::Approved { .. }
    ));

    let _ = tx.send(());
    server.await.unwrap();

    // 3. Fake server: mid-batch business failure continues; mid-batch disconnect stops and marks
    //    remaining items `NotSubmitted` with zero retry!
    let (_tmp2, paths2) = short_temp_paths("sbapp-bmid");
    fs::create_dir_all(paths2.run_dir()).unwrap();
    let sock2 = paths2.validated_daemon_socket().unwrap();
    let listener = UnixListener::bind(&sock2).unwrap();
    listener.set_nonblocking(true).unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let drop_m2 = Arc::new(AtomicBool::new(false));
    let approve_m2_hits = Arc::new(AtomicUsize::new(0));
    let approve_m3_hits = Arc::new(AtomicUsize::new(0));

    let stop_bg = Arc::clone(&stop);
    let drop_m2_bg = Arc::clone(&drop_m2);
    let m2_hits_bg = Arc::clone(&approve_m2_hits);
    let m3_hits_bg = Arc::clone(&approve_m3_hits);

    let raw_srv = std::thread::spawn(move || {
        let hello = serde_json::to_string(&HelloResponse {
            service: "raw-batch".into(),
            version: "0.1.0".into(),
            rpc_version: RPC_VERSION,
            store_schema_version: 5,
            sqlite_version: "3.51.3".into(),
            pid: 1,
        })
        .unwrap();

        while !stop_bg.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let req = read_http_request(&mut stream);
                    let first_line = req.lines().next().unwrap_or("");
                    let body = req.split_once("\r\n\r\n").map_or("", |(_, b)| b);

                    if first_line.starts_with("GET /v1/hello") {
                        write_json(&mut stream, &hello);
                    } else if first_line.starts_with("POST /v1/human/review") {
                        let parsed: HumanReviewRequest = serde_json::from_str(body).unwrap();
                        let mid = parsed.memory_id.unwrap();
                        let item = fake_pending_item(mid.as_str(), "v-1", [0u8; 32]);
                        let resp = serde_json::to_string(&HumanReviewResponse {
                            items: vec![item],
                            total: 1,
                            next_cursor: None,
                        })
                        .unwrap();
                        write_json(&mut stream, &resp);
                    } else if first_line.starts_with("POST /v1/human/approve") {
                        let parsed: HumanApproveRequest = serde_json::from_str(body).unwrap();
                        match parsed.memory_id.as_str() {
                            "m-1" => {
                                let resp = serde_json::to_string(&ApproveOutcome::Approved {
                                    memory_id: parsed.memory_id,
                                    version_id: parsed.version_id,
                                    superseded_memory_id: None,
                                    supersede_declined: false,
                                    commit_seq: 1,
                                })
                                .unwrap();
                                write_json(&mut stream, &resp);
                            }
                            "m-2" => {
                                m2_hits_bg.fetch_add(1, Ordering::SeqCst);
                                if drop_m2_bg.load(Ordering::SeqCst) {
                                    // Drop connection immediately after receiving request!
                                    drop(stream);
                                } else {
                                    let resp =
                                        serde_json::to_string(&ApproveOutcome::RejectedPinned)
                                            .unwrap();
                                    write_json(&mut stream, &resp);
                                }
                            }
                            "m-3" => {
                                m3_hits_bg.fetch_add(1, Ordering::SeqCst);
                                let resp = serde_json::to_string(&ApproveOutcome::Approved {
                                    memory_id: parsed.memory_id,
                                    version_id: parsed.version_id,
                                    superseded_memory_id: None,
                                    supersede_declined: false,
                                    commit_seq: 3,
                                })
                                .unwrap();
                                write_json(&mut stream, &resp);
                            }
                            _ => {}
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let app2 = SiltbedApp::with_clock(
        AppConfig::new(paths2, false).with_request_timeout(Duration::from_secs(2)),
        Arc::new(ScriptedPresence::always(PresenceOutcome::Verified)),
        Arc::new(MockClock::new(1_000)),
    );
    let three_items = || BatchApproveInput {
        items: ["m-1", "m-2", "m-3"]
            .into_iter()
            .map(|id| BatchApproveItemInput {
                memory_id: id.into(),
                version_id: "v-1".into(),
                content_hash: "00".repeat(32),
                expected_state: expected_proposed("v-1"),
            })
            .collect(),
        reason: None,
    };

    // Case A: m-2 fails with RejectedPinned -> m-3 still runs and succeeds!
    let res_a = app2.batch_approve(three_items()).await.unwrap();
    assert!(!res_a.stopped_on_unknown);
    assert!(matches!(
        res_a.results[0].result,
        BatchApproveItemStatus::Approved { .. }
    ));
    assert!(matches!(
        res_a.results[1].result,
        BatchApproveItemStatus::Failed { ref code, .. } if code == "rejected_pinned"
    ));
    assert!(matches!(
        res_a.results[2].result,
        BatchApproveItemStatus::Approved { .. }
    ));

    // Case B: m-2 drops connection -> OutcomeUnknown, stops immediately, m-3 NotSubmitted, 0 retries!
    approve_m2_hits.store(0, Ordering::SeqCst);
    approve_m3_hits.store(0, Ordering::SeqCst);
    drop_m2.store(true, Ordering::SeqCst);

    let res_b = app2.batch_approve(three_items()).await.unwrap();
    assert!(res_b.stopped_on_unknown);
    assert!(matches!(
        res_b.results[0].result,
        BatchApproveItemStatus::Approved { .. }
    ));
    assert!(matches!(
        res_b.results[1].result,
        BatchApproveItemStatus::OutcomeUnknown { ref error }
            if error.kind == AppErrorKind::OutcomeUnknown
    ));
    assert!(matches!(
        res_b.results[2].result,
        BatchApproveItemStatus::NotSubmitted { .. }
    ));
    assert_eq!(approve_m2_hits.load(Ordering::SeqCst), 1);
    assert_eq!(approve_m3_hits.load(Ordering::SeqCst), 0);

    stop.store(true, Ordering::SeqCst);
    raw_srv.join().unwrap();

    // Case C: daemon gone before anything is sent -> first item fails, the rest are not attempted.
    let res_c = app2.batch_approve(three_items()).await.unwrap();
    assert!(!res_c.stopped_on_unknown);
    assert!(matches!(
        res_c.results[0].result,
        BatchApproveItemStatus::Failed { .. }
    ));
    for rest in &res_c.results[1..] {
        assert!(matches!(
            rest.result,
            BatchApproveItemStatus::NotSubmitted { .. }
        ));
    }
}

#[tokio::test]
async fn mutation_outcome_unknown_all_modes_vs_unavailable_and_zero_retries() {
    #[derive(Clone, Copy)]
    enum Fault {
        EofBeforeHeaders,
        TruncatedBody,
        MalformedJson,
        HangTimeout,
    }

    for fault in [
        Fault::EofBeforeHeaders,
        Fault::TruncatedBody,
        Fault::MalformedJson,
        Fault::HangTimeout,
    ] {
        let (_tmp, paths) = short_temp_paths("sbapp-unk");
        fs::create_dir_all(paths.run_dir()).unwrap();
        let sock = paths.validated_daemon_socket().unwrap();
        let listener = UnixListener::bind(&sock).unwrap();
        listener.set_nonblocking(true).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let hits = Arc::new(AtomicUsize::new(0));
        let stop_bg = Arc::clone(&stop);
        let hits_bg = Arc::clone(&hits);

        let srv = std::thread::spawn(move || {
            let hello = serde_json::to_string(&HelloResponse {
                service: "fault-srv".into(),
                version: "0.1.0".into(),
                rpc_version: RPC_VERSION,
                store_schema_version: 5,
                sqlite_version: "3.51.3".into(),
                pid: 1,
            })
            .unwrap();

            while !stop_bg.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let req = read_http_request(&mut stream);
                        let first_line = req.lines().next().unwrap_or("");
                        if first_line.starts_with("GET /v1/hello") {
                            write_json(&mut stream, &hello);
                        } else if first_line.starts_with("POST /v1/human/pin") {
                            hits_bg.fetch_add(1, Ordering::SeqCst);
                            match fault {
                                Fault::EofBeforeHeaders => drop(stream),
                                Fault::TruncatedBody => {
                                    let _ = stream.write_all(
                                        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 200\r\nConnection: close\r\n\r\n{\"outcome\":\"pin",
                                    );
                                    let _ = stream.flush();
                                    drop(stream);
                                }
                                Fault::MalformedJson => {
                                    write_json(&mut stream, "{definitely-not-valid-json");
                                }
                                Fault::HangTimeout => {
                                    std::thread::sleep(Duration::from_millis(400));
                                }
                            }
                        } else if first_line.starts_with("POST /v1/human/access") {
                            write_json(
                                &mut stream,
                                &serde_json::to_string(&AccessPolicy {
                                    agent_mode: AgentAccessMode::Full,
                                    require_terminal: true,
                                    updated_at: 1,
                                })
                                .unwrap(),
                            );
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let app = SiltbedApp::with_clock(
            AppConfig::new(paths, false).with_request_timeout(Duration::from_millis(120)),
            Arc::new(ScriptedPresence::always(PresenceOutcome::Verified)),
            Arc::new(MockClock::new(1_000)),
        );
        // Prime handshake via hello first, and pre-verify gate.
        assert_eq!(
            app.connection_status().await.state,
            ConnectionState::Connected
        );
        app.verify_presence().await.unwrap();

        let err = app
            .pin(MemoryIdReasonInput {
                memory_id: "m-1".into(),
                expected_state: expected_proposed("v-1"),
                reason: None,
            })
            .await
            .unwrap_err();
        assert_eq!(err.kind, AppErrorKind::OutcomeUnknown);
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "mutation must NEVER be retried"
        );

        stop.store(true, Ordering::SeqCst);
        srv.join().unwrap();
    }

    // Connection never established: NotInstalled when `<root>/bin/silt` absent, DaemonUnavailable when present.
    let (_tmp_un, paths_un) = short_temp_paths("sbapp-uninst");
    let app_un = SiltbedApp::with_clock(
        AppConfig::new(paths_un.clone(), false).with_spawn_timeout(Duration::from_millis(200)),
        Arc::new(ScriptedPresence::always(PresenceOutcome::Verified)),
        Arc::new(MockClock::new(1_000)),
    );
    app_un.verify_presence().await.unwrap();
    let err_un = app_un
        .pin(MemoryIdReasonInput {
            memory_id: "m-1".into(),
            expected_state: expected_proposed("v-1"),
            reason: None,
        })
        .await
        .unwrap_err();
    assert_eq!(err_un.kind, AppErrorKind::NotInstalled);

    // Place a failing `<root>/bin/silt` -> DaemonUnavailable (NOT OutcomeUnknown!).
    fs::create_dir_all(paths_un.root().join("bin")).unwrap();
    let bin_path = paths_un.root().join("bin").join("silt");
    fs::write(&bin_path, "#!/bin/sh\nexit 1\n").unwrap();
    fs::set_permissions(&bin_path, fs::Permissions::from_mode(0o755)).unwrap();
    let err_down = app_un
        .pin(MemoryIdReasonInput {
            memory_id: "m-1".into(),
            expected_state: expected_proposed("v-1"),
            reason: None,
        })
        .await
        .unwrap_err();
    assert_eq!(err_down.kind, AppErrorKind::DaemonUnavailable);
}

#[tokio::test]
async fn connection_status_covers_all_five_states_and_never_replaces_older_daemon() {
    // 1. NotInstalled (no running daemon, no `<root>/bin/silt`).
    let (tmp, paths) = short_temp_paths("sbapp-conn");
    let app = SiltbedApp::with_clock(
        AppConfig::new(paths.clone(), true).with_spawn_timeout(Duration::from_millis(300)),
        Arc::new(ScriptedPresence::always(PresenceOutcome::Verified)),
        Arc::new(MockClock::new(1_000)),
    );
    let st = app.connection_status().await;
    assert_eq!(st.state, ConnectionState::NotInstalled);
    assert!(st.is_default_dir);
    assert_eq!(st.data_dir, paths.root().display().to_string());

    // 1b. DaemonUnavailable (`<root>/bin/silt` exists, fails to start daemon).
    let (_tmp_unavail, paths_unavail) = short_temp_paths("sbapp-unavail");
    fs::create_dir_all(paths_unavail.root().join("bin")).unwrap();
    let bad_bin = paths_unavail.root().join("bin").join("silt");
    fs::write(&bad_bin, "#!/bin/sh\nexit 1\n").unwrap();
    fs::set_permissions(&bad_bin, fs::Permissions::from_mode(0o755)).unwrap();
    let app_unavail = SiltbedApp::with_clock(
        AppConfig::new(paths_unavail, false).with_spawn_timeout(Duration::from_millis(200)),
        Arc::new(ScriptedPresence::always(PresenceOutcome::Verified)),
        Arc::new(MockClock::new(1_000)),
    );
    assert_eq!(
        app_unavail.connection_status().await.state,
        ConnectionState::DaemonUnavailable
    );

    // 2. Spawn if absent when `<root>/bin/silt` exists -> Connected!
    let marker = tmp.path().join("spawned");
    fs::create_dir_all(paths.root().join("bin")).unwrap();
    fs::create_dir_all(paths.run_dir()).unwrap();
    let bin = paths.root().join("bin").join("silt");
    fs::write(
        &bin,
        format!("#!/bin/sh\ntouch '{}'\nexit 0\n", marker.display()),
    )
    .unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();

    let sock = paths.validated_daemon_socket().unwrap();
    let marker_bg = marker.clone();
    let (tx, rx) = oneshot::channel::<()>();
    let binder = tokio::spawn(async move {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            if marker_bg.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let router = Router::new().route(
            routes::HELLO,
            get(|| async {
                Json(HelloResponse {
                    service: "spawned-memoryd".into(),
                    version: "0.1.0-spawn".into(),
                    rpc_version: RPC_VERSION,
                    store_schema_version: 5,
                    sqlite_version: "3.51.3".into(),
                    pid: 777,
                })
            }),
        );
        let _ = axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                let _ = rx.await;
            })
            .await;
    });

    let app_spawn = SiltbedApp::with_clock(
        AppConfig::new(paths.clone(), false).with_spawn_timeout(Duration::from_secs(3)),
        Arc::new(ScriptedPresence::always(PresenceOutcome::Verified)),
        Arc::new(MockClock::new(1_000)),
    );
    let st_conn = app_spawn.connection_status().await;
    assert_eq!(st_conn.state, ConnectionState::Connected);
    assert!(!st_conn.is_default_dir);
    assert_eq!(st_conn.daemon_version.as_deref(), Some("0.1.0-spawn"));
    assert_eq!(st_conn.daemon_rpc_version, Some(RPC_VERSION));
    assert!(marker.exists());
    let _ = tx.send(());
    binder.await.unwrap();

    // 3. Running older daemon -> DaemonOutdated with ZERO shutdown requests (even with bin present!).
    for (daemon_rpc, expected_state) in [
        (RPC_VERSION - 1, ConnectionState::DaemonOutdated),
        (RPC_VERSION + 1, ConnectionState::ClientOutdated),
    ] {
        let (_tmp_v, paths_v) = short_temp_paths("sbapp-ver");
        fs::create_dir_all(paths_v.run_dir()).unwrap();
        fs::create_dir_all(paths_v.root().join("bin")).unwrap();
        let bin_v = paths_v.root().join("bin").join("silt");
        fs::write(&bin_v, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&bin_v, fs::Permissions::from_mode(0o755)).unwrap();

        let sock_v = paths_v.validated_daemon_socket().unwrap();
        let listener = tokio::net::UnixListener::bind(&sock_v).unwrap();
        let shutdown_hits = Arc::new(AtomicUsize::new(0));
        let sh = Arc::clone(&shutdown_hits);
        let router = Router::new()
            .route(
                routes::HELLO,
                get(move || async move {
                    Json(HelloResponse {
                        service: "ver-memoryd".into(),
                        version: "0.0.1".into(),
                        rpc_version: daemon_rpc,
                        store_schema_version: 5,
                        sqlite_version: "3.51.3".into(),
                        pid: 1,
                    })
                }),
            )
            .route(
                routes::SHUTDOWN,
                post(move |Json(_): Json<ShutdownRequest>| {
                    let sh = Arc::clone(&sh);
                    async move {
                        sh.fetch_add(1, Ordering::SeqCst);
                        Json(ShutdownResponse { accepted: true })
                    }
                }),
            );
        let (tx_v, rx_v) = oneshot::channel::<()>();
        let srv_v = tokio::spawn(async move {
            let _ = axum::serve(listener, router)
                .with_graceful_shutdown(async move {
                    let _ = rx_v.await;
                })
                .await;
        });

        let app_v = SiltbedApp::with_clock(
            AppConfig::new(paths_v, false).with_spawn_timeout(Duration::from_secs(1)),
            Arc::new(ScriptedPresence::always(PresenceOutcome::Verified)),
            Arc::new(MockClock::new(1_000)),
        );
        let st_v = app_v.connection_status().await;
        assert_eq!(st_v.state, expected_state);
        assert_eq!(st_v.daemon_rpc_version, Some(daemon_rpc));
        assert_eq!(shutdown_hits.load(Ordering::SeqCst), 0);

        let _ = tx_v.send(());
        srv_v.await.unwrap();
    }
}

fn read_http_request(stream: &mut std::os::unix::net::UnixStream) -> String {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    let mut header_end = None;
    let mut content_len = 0usize;
    loop {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if header_end.is_none()
                    && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    header_end = Some(pos + 4);
                    let headers = String::from_utf8_lossy(&buf[..pos]);
                    for line in headers.lines() {
                        if let Some((k, v)) = line.split_once(':')
                            && k.trim().eq_ignore_ascii_case("content-length")
                        {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                if let Some(end) = header_end
                    && buf.len() >= end + content_len
                {
                    break;
                }
            }
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

fn write_json(stream: &mut std::os::unix::net::UnixStream, body: &str) {
    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

fn fake_pending_item(memory_id: &str, version_id: &str, hash: [u8; 32]) -> PendingReviewItem {
    PendingReviewItem {
        memory_id: MemoryId::from_raw(memory_id),
        scope: Scope::Global,
        project_id: None,
        lifecycle: Lifecycle::Durable,
        topic_key: None,
        head_version_id: VersionId::from_raw(version_id),
        head_state: HeadState::Proposed,
        head_category: Category::Fact,
        head_stance: Stance::Affirmed,
        head_title: format!("Title {memory_id}"),
        head_body: "Body".into(),
        head_reason: "Reason".into(),
        head_content_hash: hash,
        head_recorded_at: 1_000,
        head_valid_from: None,
        head_valid_to: None,
        head_expires_at: None,
        head_supersedes_memory_id: None,
        head_provider: Some("claude_code".into()),
        head_native_session_id: Some("sess-fake".into()),
        effective_version_id: None,
        effective_basis: None,
        effective_detail: None,
        pinned_at: None,
        needs_approval: true,
        pending_archive_proposal: None,
        pending_supersede: None,
        head_evidence: Vec::new(),
        effective_evidence_stale: false,
        background: false,
    }
}

#[tokio::test]
async fn edit_and_approve_sanitized_display_roundtrip_approves_without_new_version_and_real_edit_creates_v2()
 {
    let (_tmp, paths) = short_temp_paths("sbapp-sanrt");
    let cwd = "/work/sanrt-proj";
    let (tx, server) = start_real_daemon(&paths, None, 10_000);
    let agent = AgentClient::new(paths.clone());

    let app = SiltbedApp::with_clock(
        AppConfig::new(paths.clone(), false),
        Arc::new(ScriptedPresence::always(PresenceOutcome::Verified)),
        Arc::new(MockClock::new(10_000)),
    );

    let raw_title = "Sanitized\u{200B} Title";
    let raw_body = "Line 1\twith tab\r\nLine 2\u{200B}invisible";
    let RememberOutcome::Written { state: s1, .. } = agent
        .remember(&agent_remember_req(
            cwd,
            "sess-sanrt",
            raw_title,
            raw_body,
            Some("Remember to keep formatting stable."),
        ))
        .await
        .unwrap()
    else {
        panic!("expected Written");
    };
    let m1 = s1.memory_id.as_str().to_string();
    let v1 = s1.version_id.as_str().to_string();

    let reviews = app
        .list_pending_reviews(ReviewFilterInput::default())
        .await
        .unwrap();
    assert_eq!(reviews.items.len(), 1);
    let r1 = &reviews.items[0];
    assert!(r1.hidden_chars);
    assert_ne!(r1.head_title, raw_title);
    assert_ne!(r1.head_body, raw_body);

    // Passing back the exact display-sanitized title & body must route to plain `approve`,
    // keeping version count at 1 and preserving v1's evidence row!
    let approved = app
        .edit_and_approve(EditAndApproveInput {
            memory_id: m1.clone(),
            expected_version: v1.clone(),
            expected_content_hash: r1.head_content_hash.clone(),
            expected_state: expected_from_review(r1),
            category: MemoryCategoryView::Decision,
            stance: MemoryStanceView::Affirmed,
            title: r1.head_title.clone(),
            body: r1.head_body.clone(),
            reason: "approve displayed text unchanged".into(),
            supersede_decision: None,
        })
        .await
        .unwrap();
    assert!(
        matches!(
            approved,
            EditAndApproveOutcomeView::ApprovedExisting { ref version_id, .. } if version_id == &v1
        ),
        "expected ApprovedExisting when passing back display-sanitized text, got {approved:?}"
    );

    let MemoryDetailOutcomeView::Found(det1) = app
        .memory_detail(MemoryDetailInput {
            memory_id: m1.clone(),
            version_id: None,
        })
        .await
        .unwrap()
    else {
        panic!("expected detail");
    };
    assert_eq!(det1.versions_total, 1);
    assert_eq!(det1.version.version_id, v1);
    assert_eq!(
        det1.version.evidence.len(),
        1,
        "plain approve must preserve v1 evidence row"
    );

    // Actually changing a single character must route to `edit` and create v2!
    let mut modified_body = det1.version.body.clone();
    modified_body.push('!');
    let edited = app
        .edit_and_approve(EditAndApproveInput {
            memory_id: m1.clone(),
            expected_version: v1.clone(),
            expected_content_hash: det1.version.content_hash.clone(),
            expected_state: expected_from_detail(&det1),
            category: MemoryCategoryView::Decision,
            stance: MemoryStanceView::Affirmed,
            title: det1.version.title.clone(),
            body: modified_body,
            reason: "changed one character".into(),
            supersede_decision: None,
        })
        .await
        .unwrap();
    assert!(
        matches!(edited, EditAndApproveOutcomeView::Edited { ref state, .. } if state.version_id != v1),
        "expected Edited when body changed by one char, got {edited:?}"
    );

    let MemoryDetailOutcomeView::Found(det2) = app
        .memory_detail(MemoryDetailInput {
            memory_id: m1,
            version_id: None,
        })
        .await
        .unwrap()
    else {
        panic!("expected detail after edit");
    };
    assert_eq!(det2.versions_total, 2);

    let _ = tx.send(());
    server.await.unwrap();
}

#[tokio::test]
async fn mutation_unparseable_non_2xx_error_is_outcome_unknown_and_stops_batch_while_valid_error_and_reads_unchanged()
 {
    let (_tmp, paths) = short_temp_paths("sbapp-httperr");
    fs::create_dir_all(paths.run_dir()).unwrap();
    let sock = paths.validated_daemon_socket().unwrap();
    let listener = UnixListener::bind(&sock).unwrap();
    listener.set_nonblocking(true).unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let pin_hits = Arc::new(AtomicUsize::new(0));
    let m3_hits = Arc::new(AtomicUsize::new(0));
    let stop_bg = Arc::clone(&stop);
    let pin_hits_bg = Arc::clone(&pin_hits);
    let m3_hits_bg = Arc::clone(&m3_hits);

    let srv = std::thread::spawn(move || {
        let hello = serde_json::to_string(&HelloResponse {
            service: "http-err-srv".into(),
            version: "0.1.0".into(),
            rpc_version: RPC_VERSION,
            store_schema_version: 5,
            sqlite_version: "3.51.3".into(),
            pid: 1,
        })
        .unwrap();

        while !stop_bg.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let req = read_http_request(&mut stream);
                    let first_line = req.lines().next().unwrap_or("");
                    let body = req.split_once("\r\n\r\n").map_or("", |(_, b)| b);

                    if first_line.starts_with("GET /v1/hello") {
                        write_json(&mut stream, &hello);
                    } else if first_line.starts_with("POST /v1/human/pin") {
                        pin_hits_bg.fetch_add(1, Ordering::SeqCst);
                        let _ = stream.write_all(
                            b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 1\r\nConnection: close\r\n\r\n{",
                        );
                        let _ = stream.flush();
                    } else if first_line.starts_with("POST /v1/human/unpin") {
                        let env = serde_json::to_string(&ErrorEnvelope {
                            error: ErrorBody {
                                code: routes::error_codes::INTERNAL.into(),
                                message: "structured failure".into(),
                            },
                        })
                        .unwrap();
                        let resp = format!(
                            "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{env}",
                            env.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.flush();
                    } else if first_line.starts_with("POST /v1/human/status") {
                        let _ = stream.write_all(
                            b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 1\r\nConnection: close\r\n\r\n{",
                        );
                        let _ = stream.flush();
                    } else if first_line.starts_with("POST /v1/human/review") {
                        let parsed: HumanReviewRequest = serde_json::from_str(body).unwrap();
                        let mid = parsed.memory_id.unwrap();
                        let resp = serde_json::to_string(&HumanReviewResponse {
                            items: vec![fake_pending_item(mid.as_str(), "v-1", [0u8; 32])],
                            total: 1,
                            next_cursor: None,
                        })
                        .unwrap();
                        write_json(&mut stream, &resp);
                    } else if first_line.starts_with("POST /v1/human/approve") {
                        let parsed: HumanApproveRequest = serde_json::from_str(body).unwrap();
                        match parsed.memory_id.as_str() {
                            "m-1" => {
                                let resp = serde_json::to_string(&ApproveOutcome::Approved {
                                    memory_id: parsed.memory_id,
                                    version_id: parsed.version_id,
                                    superseded_memory_id: None,
                                    supersede_declined: false,
                                    commit_seq: 1,
                                })
                                .unwrap();
                                write_json(&mut stream, &resp);
                            }
                            "m-2" => {
                                let _ = stream.write_all(
                                    b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 8\r\nConnection: close\r\n\r\nnot json",
                                );
                                let _ = stream.flush();
                            }
                            "m-3" => {
                                m3_hits_bg.fetch_add(1, Ordering::SeqCst);
                                let resp = serde_json::to_string(&ApproveOutcome::Approved {
                                    memory_id: parsed.memory_id,
                                    version_id: parsed.version_id,
                                    superseded_memory_id: None,
                                    supersede_declined: false,
                                    commit_seq: 3,
                                })
                                .unwrap();
                                write_json(&mut stream, &resp);
                            }
                            _ => {}
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let app = SiltbedApp::with_clock(
        AppConfig::new(paths, false).with_request_timeout(Duration::from_secs(2)),
        Arc::new(ScriptedPresence::always(PresenceOutcome::Verified)),
        Arc::new(MockClock::new(1_000)),
    );
    app.verify_presence().await.unwrap();

    // 1. Unparseable 500 on mutation -> OutcomeUnknown, zero retries.
    let err_pin = app
        .pin(MemoryIdReasonInput {
            memory_id: "m-1".into(),
            expected_state: expected_proposed("v-1"),
            reason: None,
        })
        .await
        .unwrap_err();
    assert_eq!(err_pin.kind, AppErrorKind::OutcomeUnknown);
    assert_eq!(pin_hits.load(Ordering::SeqCst), 1);

    // 2. Valid structured ErrorEnvelope on mutation -> stays DaemonError with code `internal`.
    let err_unpin = app
        .unpin(MemoryIdReasonInput {
            memory_id: "m-1".into(),
            expected_state: expected_proposed("v-1"),
            reason: None,
        })
        .await
        .unwrap_err();
    assert_eq!(err_unpin.kind, AppErrorKind::DaemonError);
    assert_eq!(
        err_unpin.code.as_deref(),
        Some(routes::error_codes::INTERNAL)
    );

    // 3. Unparseable 500 on read -> stays DaemonError (not OutcomeUnknown).
    let err_read = app.daemon_status().await.unwrap_err();
    assert_eq!(err_read.kind, AppErrorKind::DaemonError);

    // 4. Unparseable 502 mid-batch -> OutcomeUnknown stops batch, m-3 NotSubmitted with 0 hits.
    let batch = app
        .batch_approve(BatchApproveInput {
            items: ["m-1", "m-2", "m-3"]
                .into_iter()
                .map(|id| BatchApproveItemInput {
                    memory_id: id.into(),
                    version_id: "v-1".into(),
                    content_hash: "00".repeat(32),
                    expected_state: expected_proposed("v-1"),
                })
                .collect(),
            reason: None,
        })
        .await
        .unwrap();
    assert!(batch.stopped_on_unknown);
    assert!(matches!(
        batch.results[0].result,
        BatchApproveItemStatus::Approved { .. }
    ));
    assert!(matches!(
        batch.results[1].result,
        BatchApproveItemStatus::OutcomeUnknown { ref error }
            if error.kind == AppErrorKind::OutcomeUnknown
    ));
    assert!(matches!(
        batch.results[2].result,
        BatchApproveItemStatus::NotSubmitted { .. }
    ));
    assert_eq!(m3_hits.load(Ordering::SeqCst), 0);

    stop.store(true, Ordering::SeqCst);
    srv.join().unwrap();
}

#[tokio::test]
async fn desktop_post_shutting_down_does_not_resend_and_next_operation_rehandshakes() {
    let (_tmp, paths) = short_temp_paths("sbapp-sd");
    fs::create_dir_all(paths.run_dir()).unwrap();
    fs::create_dir_all(paths.root().join("bin")).unwrap();
    let bin = paths.root().join("bin").join("silt");
    fs::write(&bin, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();

    let sock = paths.validated_daemon_socket().unwrap();
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();

    let hello_hits = Arc::new(AtomicUsize::new(0));
    let pin_hits = Arc::new(AtomicUsize::new(0));
    let h_hits = Arc::clone(&hello_hits);
    let p_hits = Arc::clone(&pin_hits);

    let router = Router::new()
        .route(
            routes::HELLO,
            get(move || {
                let h_hits = Arc::clone(&h_hits);
                async move {
                    h_hits.fetch_add(1, Ordering::SeqCst);
                    Json(HelloResponse {
                        service: "sd-srv".into(),
                        version: "0.1.0".into(),
                        rpc_version: RPC_VERSION,
                        store_schema_version: 5,
                        sqlite_version: "3.51.3".into(),
                        pid: 1,
                    })
                }
            }),
        )
        .route(
            routes::HUMAN_PIN,
            post(move || {
                let p_hits = Arc::clone(&p_hits);
                async move {
                    let n = p_hits.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        (
                            StatusCode::SERVICE_UNAVAILABLE,
                            Json(ErrorEnvelope {
                                error: ErrorBody {
                                    code: routes::error_codes::SHUTTING_DOWN.into(),
                                    message: "daemon restarting".into(),
                                },
                            }),
                        )
                            .into_response()
                    } else {
                        Json(PinOutcome::Pinned {
                            memory_id: MemoryId::from_raw("m-1"),
                            commit_seq: 1,
                        })
                        .into_response()
                    }
                }
            }),
        );

    let (tx, rx) = oneshot::channel::<()>();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                let _ = rx.await;
            })
            .await;
    });

    let app = SiltbedApp::with_clock(
        AppConfig::new(paths, false).with_spawn_timeout(Duration::from_secs(1)),
        Arc::new(ScriptedPresence::always(PresenceOutcome::Verified)),
        Arc::new(MockClock::new(1_000)),
    );
    app.verify_presence().await.unwrap();

    // First pin receives structured `shutting_down`: MUST NOT resend!
    let err = app
        .pin(MemoryIdReasonInput {
            memory_id: "m-1".into(),
            expected_state: expected_proposed("v-1"),
            reason: None,
        })
        .await
        .unwrap_err();
    assert_eq!(err.kind, AppErrorKind::DaemonError);
    assert_eq!(
        err.code.as_deref(),
        Some(routes::error_codes::SHUTTING_DOWN)
    );
    assert_eq!(
        pin_hits.load(Ordering::SeqCst),
        1,
        "desktop NoReplace POST must NEVER resend after shutting_down"
    );
    assert_eq!(hello_hits.load(Ordering::SeqCst), 1);

    // Handshake cache was cleared, so the next operation re-handshakes via `/v1/hello` and succeeds.
    let ok = app
        .pin(MemoryIdReasonInput {
            memory_id: "m-1".into(),
            expected_state: expected_proposed("v-1"),
            reason: None,
        })
        .await
        .unwrap();
    assert!(matches!(ok, PinOutcomeView::Pinned { .. }));
    assert_eq!(hello_hits.load(Ordering::SeqCst), 2);
    assert_eq!(pin_hits.load(Ordering::SeqCst), 2);

    let _ = tx.send(());
    srv.await.unwrap();
}

#[tokio::test]
async fn subsequent_hello_rechecks_protocol_version_both_directions_without_shutdown() {
    for (second_rpc, expected_state) in [
        (RPC_VERSION + 1, ConnectionState::ClientOutdated),
        (RPC_VERSION - 1, ConnectionState::DaemonOutdated),
    ] {
        let (_tmp, paths) = short_temp_paths("sbapp-2h");
        fs::create_dir_all(paths.run_dir()).unwrap();
        fs::create_dir_all(paths.root().join("bin")).unwrap();
        let bin = paths.root().join("bin").join("silt");
        fs::write(&bin, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();

        let sock = paths.validated_daemon_socket().unwrap();
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();

        let hello_calls = Arc::new(AtomicUsize::new(0));
        let shutdown_calls = Arc::new(AtomicUsize::new(0));
        let hc = Arc::clone(&hello_calls);
        let sc = Arc::clone(&shutdown_calls);

        let router = Router::new()
            .route(
                routes::HELLO,
                get(move || {
                    let hc = Arc::clone(&hc);
                    async move {
                        let n = hc.fetch_add(1, Ordering::SeqCst);
                        // 1st call matches; 2nd and 3rd return mismatched protocol version.
                        let rpc_version = if n == 0 { RPC_VERSION } else { second_rpc };
                        Json(HelloResponse {
                            service: "ver-drift".into(),
                            version: "0.1.0".into(),
                            rpc_version,
                            store_schema_version: 5,
                            sqlite_version: "3.51.3".into(),
                            pid: 1,
                        })
                    }
                }),
            )
            .route(
                routes::SHUTDOWN,
                post(move |Json(_): Json<ShutdownRequest>| {
                    let sc = Arc::clone(&sc);
                    async move {
                        sc.fetch_add(1, Ordering::SeqCst);
                        Json(ShutdownResponse { accepted: true })
                    }
                }),
            );

        let (tx, rx) = oneshot::channel::<()>();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, router)
                .with_graceful_shutdown(async move {
                    let _ = rx.await;
                })
                .await;
        });

        let app = SiltbedApp::with_clock(
            AppConfig::new(paths, false).with_spawn_timeout(Duration::from_secs(1)),
            Arc::new(ScriptedPresence::always(PresenceOutcome::Verified)),
            Arc::new(MockClock::new(1_000)),
        );

        // 1st hello succeeds and caches handshake.
        assert_eq!(
            app.connection_status().await.state,
            ConnectionState::Connected
        );
        // 2nd hello observes protocol drift -> reports exact outdated state AND clears handshake cache.
        let second = app.connection_status().await;
        assert_eq!(second.state, expected_state);
        assert_eq!(second.daemon_rpc_version, Some(second_rpc));

        // 3rd call (non-hello RPC) must re-handshake instead of assuming verified!
        let err = app.access_policy().await.unwrap_err();
        let expected_err_kind = if expected_state == ConnectionState::ClientOutdated {
            AppErrorKind::ClientOutdated
        } else {
            AppErrorKind::DaemonOutdated
        };
        assert_eq!(err.kind, expected_err_kind);
        assert_eq!(hello_calls.load(Ordering::SeqCst), 3);
        assert_eq!(
            shutdown_calls.load(Ordering::SeqCst),
            0,
            "NoReplace must NEVER send /v1/shutdown"
        );

        let _ = tx.send(());
        srv.await.unwrap();
    }
}

#[tokio::test]
async fn edit_and_approve_not_head_preserves_real_memory_id() {
    let (_tmp, paths) = short_temp_paths("sbapp-nh");
    let cwd = "/work/nh-proj";
    let (tx, server) = start_real_daemon(&paths, None, 10_000);
    let agent = AgentClient::new(paths.clone());

    let app = SiltbedApp::with_clock(
        AppConfig::new(paths.clone(), false),
        Arc::new(ScriptedPresence::always(PresenceOutcome::Verified)),
        Arc::new(MockClock::new(10_000)),
    );

    let RememberOutcome::Written { state: s1, .. } = agent
        .remember(&agent_remember_req(
            cwd, "sess-nh", "V1 Title", "V1 Body", None,
        ))
        .await
        .unwrap()
    else {
        panic!("expected Written v1");
    };
    let mid = s1.memory_id.as_str().to_string();
    let v1 = s1.version_id.as_str().to_string();

    // Open v1 to capture its exact content_hash, approve v1, then agent adds v2 so head is v2.
    let MemoryDetailOutcomeView::Found(det1) = app
        .memory_detail(MemoryDetailInput {
            memory_id: mid.clone(),
            version_id: Some(v1.clone()),
        })
        .await
        .unwrap()
    else {
        panic!("expected detail v1");
    };
    let v1_hash = det1.version.content_hash.clone();
    assert!(matches!(
        app.approve(ApproveInput {
            memory_id: mid.clone(),
            version_id: v1.clone(),
            content_hash: v1_hash.clone(),
            expected_state: expected_from_detail(&det1),
            supersede_decision: None,
            reason: None,
        })
        .await
        .unwrap(),
        ApproveOutcomeView::Approved { .. }
    ));

    let mut req_v2 = agent_remember_req(cwd, "sess-nh", "V2 Title", "V2 Body", None);
    req_v2.memory_id = Some(s1.memory_id.clone());
    req_v2.expected_version = Some(s1.version_id.clone());
    let RememberOutcome::Written { state: s2, .. } = agent.remember(&req_v2).await.unwrap() else {
        panic!("expected Written v2");
    };
    let v2 = s2.version_id.as_str().to_string();

    // Now revoke v1 so v1 is neither effective nor head (head is v2, effective is None).
    let st_before_revoke = live_expected_state(&app, &mid).await;
    assert!(matches!(
        app.revoke(MemoryIdReasonInput {
            memory_id: mid.clone(),
            expected_state: st_before_revoke,
            reason: None,
        })
        .await
        .unwrap(),
        RevokeOutcomeView::Revoked { .. }
    ));

    // Calling `edit_and_approve` targeting v1 with unchanged fields and matching current header
    // state routes to `approve(mid, v1)`, which returns `ApproveOutcome::NotHead { head_version_id: v2 }`.
    let st_live = live_expected_state(&app, &mid).await;
    let out = app
        .edit_and_approve(EditAndApproveInput {
            memory_id: mid.clone(),
            expected_version: v1,
            expected_content_hash: v1_hash,
            expected_state: st_live,
            category: MemoryCategoryView::Decision,
            stance: MemoryStanceView::Affirmed,
            title: "V1 Title".into(),
            body: "V1 Body".into(),
            reason: "stale approve".into(),
            supersede_decision: None,
        })
        .await
        .unwrap();
    assert_eq!(
        out,
        EditAndApproveOutcomeView::VersionConflict {
            memory_id: mid,
            head_version_id: v2,
        }
    );

    let _ = tx.send(());
    server.await.unwrap();
}

#[tokio::test]
async fn memory_detail_returns_memory_changed_error_when_head_still_mismatches_on_second_attempt() {
    let (_tmp, paths) = short_temp_paths("sbapp-drift2");
    fs::create_dir_all(paths.run_dir()).unwrap();
    let sock = paths.validated_daemon_socket().unwrap();
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();

    let st = DriftState {
        open_calls: Arc::new(AtomicUsize::new(0)),
        hist_calls: Arc::new(AtomicUsize::new(0)),
    };

    let router = Router::new()
        .route(
            routes::HELLO,
            get(|| async {
                Json(HelloResponse {
                    service: "fake".into(),
                    version: "0.1.0".into(),
                    rpc_version: RPC_VERSION,
                    store_schema_version: 5,
                    sqlite_version: "3.51.3".into(),
                    pid: 1,
                })
            }),
        )
        .route(
            routes::HUMAN_ACCESS,
            post(|| async { Json(AccessPolicy::default_full()) }),
        )
        .route(
            routes::HUMAN_OPEN,
            post(
                |State(s): State<DriftState>, Json(_): Json<HumanOpenRequest>| async move {
                    let n = s.open_calls.fetch_add(1, Ordering::SeqCst);
                    let head_vid = if n == 0 { "v-1" } else { "v-2" };
                    Json(OpenOutcome::Memory(Box::new(MemoryDetail {
                        memory_id: MemoryId::from_raw("m-drift"),
                        scope: Scope::Global,
                        project_id: None,
                        lifecycle: Lifecycle::Durable,
                        topic_key: None,
                        head_version_id: VersionId::from_raw(head_vid),
                        head_state: HeadState::Proposed,
                        effective_version_id: None,
                        effective_basis: None,
                        superseded_by: None,
                        pinned_at: None,
                        archived_at: None,
                        version: VersionDetail {
                            meta: VersionMeta {
                                version_id: VersionId::from_raw(head_vid),
                                category: Category::Fact,
                                stance: Stance::Affirmed,
                                author_kind: AuthorKind::Agent,
                                recorded_at: 100,
                                valid_from: None,
                                valid_to: None,
                                expires_at: None,
                            },
                            content_hash: [1u8; 32],
                            title: format!("Title {head_vid}"),
                            body: "Body".into(),
                            reason: "Reason".into(),
                            refs: Vec::new(),
                            evidence: Vec::new(),
                        },
                        unverified: true,
                        other_versions: Vec::new(),
                        other_versions_total: 0,
                    })))
                },
            ),
        )
        .route(
            routes::HUMAN_MEMORY_HISTORY,
            post(
                |State(s): State<DriftState>, Json(_): Json<HumanMemoryHistoryRequest>| async move {
                    let n = s.hist_calls.fetch_add(1, Ordering::SeqCst);
                    let hist_head = if n == 0 { "v-2" } else { "v-3" };
                    Json(MemoryHistoryOutcome::Found(MemoryHistory {
                        memory_id: MemoryId::from_raw("m-drift"),
                        head_version_id: VersionId::from_raw(hist_head),
                        versions: Vec::new(),
                        versions_total: 3,
                        actions: Vec::new(),
                        actions_total: 0,
                        anchor: None,
                        anchor_version_id: None,
                        pending_archive_proposal: None,
                        pending_supersede: None,
                    }))
                },
            ),
        )
        .with_state(st.clone());

    let (tx, rx) = oneshot::channel::<()>();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                let _ = rx.await;
            })
            .await;
    });

    let app = SiltbedApp::with_clock(
        AppConfig::new(paths, false),
        Arc::new(ScriptedPresence::always(PresenceOutcome::Verified)),
        Arc::new(MockClock::new(1_000)),
    );
    let err = app
        .memory_detail(MemoryDetailInput {
            memory_id: "m-drift".into(),
            version_id: None,
        })
        .await
        .unwrap_err();
    assert_eq!(err.kind, AppErrorKind::DaemonError);
    assert_eq!(err.code.as_deref(), Some("memory_changed"));
    assert_eq!(st.open_calls.load(Ordering::SeqCst), 2);
    assert_eq!(st.hist_calls.load(Ordering::SeqCst), 2);

    let _ = tx.send(());
    srv.await.unwrap();
}

/// Real-daemon E2E test for §11.4:
/// 1. Dismissed elsewhere -> stale UI `approve` & `edit_and_approve` get HTTP 409 `memory_changed`
///    (definite `DaemonError`, never `OutcomeUnknown`, content-free, zero writes).
/// 2. Archive proposal R1 replaced by R2 on same head version -> stale UI `dismiss_archive` and
///    `archive` get HTTP 409 `memory_changed`, leaving R2 intact and memory unarchived.
/// 3. `memory_detail` populates `pending_archive_proposal` and version-scoped `anchor`.
#[tokio::test]
async fn real_daemon_e2e_expected_state_blocks_stale_approve_after_dismiss_and_replaced_archive_proposal()
 {
    let (_tmp, paths) = short_temp_paths("sbapp-e2e-es");
    let cwd = "/work/e2e-es-proj";
    let (tx, server) = start_real_daemon(&paths, None, 10_000);
    let agent = AgentClient::new(paths.clone());
    let human_raw = HumanClient::new(paths.clone());

    let app = SiltbedApp::with_clock(
        AppConfig::new(paths.clone(), false),
        Arc::new(ScriptedPresence::always(PresenceOutcome::Verified)),
        Arc::new(MockClock::new(10_000)),
    );

    // Scenario 1: Another client dismisses proposed v1; stale UI tries to approve & edit_and_approve.
    let secret_title_canary = "CANARY_DISMISS_TITLE_409";
    let secret_body_canary = "CANARY_DISMISS_BODY_409";
    let RememberOutcome::Written { state: s1, .. } = agent
        .remember(&agent_remember_req(
            cwd,
            "s-e2e-1",
            secret_title_canary,
            secret_body_canary,
            None,
        ))
        .await
        .unwrap()
    else {
        panic!("expected Written s1");
    };
    let reviews = app
        .list_pending_reviews(ReviewFilterInput::default())
        .await
        .unwrap();
    let seen_r1 = reviews
        .items
        .iter()
        .find(|i| i.memory_id == s1.memory_id.as_str())
        .expect("s1 pending");
    let stale_state_s1 = expected_from_review(seen_r1);

    // Another client dismisses s1.
    assert!(matches!(
        human_raw
            .dismiss(&siltbed_core::api::human::HumanDismissRequest {
                memory_id: s1.memory_id.clone(),
                version_id: s1.version_id.clone(),
                reason: Some("dismissed elsewhere".into()),
                expected_state: None,
            })
            .await
            .unwrap(),
        siltbed_core::api::memory::DismissOutcome::Dismissed { .. }
    ));

    let seq_after_dismiss = human_raw.status().await.unwrap().store.latest_seq;

    // Stale UI `approve` -> 409 `memory_changed`, NOT OutcomeUnknown, zero writes, content-free!
    let err_approve = app
        .approve(ApproveInput {
            memory_id: seen_r1.memory_id.clone(),
            version_id: seen_r1.head_version_id.clone(),
            content_hash: seen_r1.head_content_hash.clone(),
            expected_state: stale_state_s1.clone(),
            supersede_decision: None,
            reason: None,
        })
        .await
        .unwrap_err();
    assert_eq!(err_approve.kind, AppErrorKind::DaemonError);
    assert_eq!(
        err_approve.code.as_deref(),
        Some(routes::error_codes::MEMORY_CHANGED)
    );
    let err_json = serde_json::to_string(&err_approve).unwrap();
    assert!(!err_json.contains(secret_title_canary));
    assert!(!err_json.contains(secret_body_canary));
    assert_eq!(
        human_raw.status().await.unwrap().store.latest_seq,
        seq_after_dismiss
    );

    // Also verify the raw daemon HTTP status is 409 Conflict with content-free JSON body.
    {
        let raw_err = human_raw
            .approve(&HumanApproveRequest {
                memory_id: s1.memory_id.clone(),
                version_id: s1.version_id.clone(),
                content_hash: siltbed_core::api::decode_hex32(&seen_r1.head_content_hash).unwrap(),
                supersede_decision: None,
                reason: None,
                expected_state: Some(stale_state_s1.clone().into()),
            })
            .await
            .unwrap_err();
        match raw_err {
            siltbed_rpc::ApiError::Remote {
                status,
                code,
                message,
            } => {
                assert_eq!(status, StatusCode::CONFLICT);
                assert_eq!(code, routes::error_codes::MEMORY_CHANGED);
                assert!(!message.contains(secret_title_canary));
                assert!(!message.contains(secret_body_canary));
            }
            other => panic!("expected HTTP 409 ApiError::Remote, got {other:?}"),
        }
    }

    // Stale UI `edit_and_approve` (unchanged AND changed) -> `memory_changed`, zero writes!
    let err_edit_unchanged = app
        .edit_and_approve(EditAndApproveInput {
            memory_id: seen_r1.memory_id.clone(),
            expected_version: seen_r1.head_version_id.clone(),
            expected_content_hash: seen_r1.head_content_hash.clone(),
            expected_state: stale_state_s1.clone(),
            category: seen_r1.head_category,
            stance: seen_r1.head_stance,
            title: seen_r1.head_title.clone(),
            body: seen_r1.head_body.clone(),
            reason: String::new(),
            supersede_decision: None,
        })
        .await
        .unwrap_err();
    assert_eq!(err_edit_unchanged.kind, AppErrorKind::DaemonError);
    assert_eq!(
        err_edit_unchanged.code.as_deref(),
        Some(routes::error_codes::MEMORY_CHANGED)
    );
    let err_edit_changed = app
        .edit_and_approve(EditAndApproveInput {
            memory_id: seen_r1.memory_id.clone(),
            expected_version: seen_r1.head_version_id.clone(),
            expected_content_hash: seen_r1.head_content_hash.clone(),
            expected_state: stale_state_s1,
            category: seen_r1.head_category,
            stance: seen_r1.head_stance,
            title: "Edited title".into(),
            body: "Edited body".into(),
            reason: "refine".into(),
            supersede_decision: None,
        })
        .await
        .unwrap_err();
    assert_eq!(err_edit_changed.kind, AppErrorKind::DaemonError);
    assert_eq!(
        err_edit_changed.code.as_deref(),
        Some(routes::error_codes::MEMORY_CHANGED)
    );
    assert_eq!(
        human_raw.status().await.unwrap().store.latest_seq,
        seq_after_dismiss
    );

    // Scenario 2: Archive proposal R1 replaced by R2 on the exact same head version.
    let RememberOutcome::Written { state: s2, .. } = agent
        .remember(&agent_remember_req(
            cwd,
            "s-e2e-2",
            "Archive target",
            "Important rule to keep",
            None,
        ))
        .await
        .unwrap()
    else {
        panic!("expected Written s2");
    };
    let rev_s2 = app
        .list_pending_reviews(ReviewFilterInput {
            memory_id: Some(s2.memory_id.as_str().into()),
            ..ReviewFilterInput::default()
        })
        .await
        .unwrap();
    let r_s2 = &rev_s2.items[0];
    assert!(matches!(
        app.approve(ApproveInput {
            memory_id: r_s2.memory_id.clone(),
            version_id: r_s2.head_version_id.clone(),
            content_hash: r_s2.head_content_hash.clone(),
            expected_state: expected_from_review(r_s2),
            supersede_decision: None,
            reason: None,
        })
        .await
        .unwrap(),
        ApproveOutcomeView::Approved { .. }
    ));

    // Agent proposes archive R1.
    assert!(matches!(
        agent
            .archive(&AgentArchiveRequest {
                context: AgentContext {
                    provider: "claude_code".into(),
                    native_session_id: Some("s-e2e-2".into()),
                    t3_thread_id: None,
                    cwd: Some(cwd.into()),
                    git_remote: None,
                    git_common_dir: None,
                    git_branch: None,
                },
                memory_id: s2.memory_id.clone(),
                expected_version: Some(s2.version_id.clone()),
                reason: "proposal R1".into(),
            })
            .await
            .unwrap(),
        siltbed_core::api::memory::ArchiveOutcome::ProposedArchive { .. }
    ));

    let archive_review_page = app
        .list_pending_reviews(ReviewFilterInput {
            memory_id: Some(s2.memory_id.as_str().into()),
            ..ReviewFilterInput::default()
        })
        .await
        .unwrap();
    let seen_r1_arch = &archive_review_page.items[0];
    let r1_review_id = seen_r1_arch
        .pending_archive_proposal
        .as_ref()
        .expect("R1 open")
        .review_id
        .clone();
    let stale_archive_state = expected_from_review(seen_r1_arch);

    // Elsewhere: R1 is dismissed and a new archive proposal R2 is created on the same head version.
    assert!(matches!(
        human_raw
            .dismiss_archive(&siltbed_core::api::human::HumanDismissArchiveRequest {
                memory_id: s2.memory_id.clone(),
                reason: Some("reject R1".into()),
                expected_state: None,
            })
            .await
            .unwrap(),
        siltbed_core::api::memory::DismissArchiveOutcome::Dismissed { .. }
    ));
    assert!(matches!(
        agent
            .archive(&AgentArchiveRequest {
                context: AgentContext {
                    provider: "codex".into(),
                    native_session_id: Some("s-e2e-3".into()),
                    t3_thread_id: None,
                    cwd: Some(cwd.into()),
                    git_remote: None,
                    git_common_dir: None,
                    git_branch: None,
                },
                memory_id: s2.memory_id.clone(),
                expected_version: Some(s2.version_id.clone()),
                reason: "proposal R2".into(),
            })
            .await
            .unwrap(),
        siltbed_core::api::memory::ArchiveOutcome::ProposedArchive { .. }
    ));

    let MemoryDetailOutcomeView::Found(det_r2) = app
        .memory_detail(MemoryDetailInput {
            memory_id: s2.memory_id.as_str().into(),
            version_id: None,
        })
        .await
        .unwrap()
    else {
        panic!("expected detail with R2");
    };
    let r2_review_id = det_r2
        .pending_archive_proposal
        .as_ref()
        .expect("R2 open in memory_detail")
        .review_id
        .clone();
    assert_ne!(r1_review_id, r2_review_id);
    let seq_after_r2 = human_raw.status().await.unwrap().store.latest_seq;

    // Stale UI holding R1 calls `dismiss_archive` -> 409 `memory_changed`, R2 stays open!
    let err_da = app
        .dismiss_archive(MemoryIdReasonInput {
            memory_id: s2.memory_id.as_str().into(),
            expected_state: stale_archive_state.clone(),
            reason: None,
        })
        .await
        .unwrap_err();
    assert_eq!(err_da.kind, AppErrorKind::DaemonError);
    assert_eq!(
        err_da.code.as_deref(),
        Some(routes::error_codes::MEMORY_CHANGED)
    );

    // Stale UI holding R1 calls `archive` -> 409 `memory_changed`, memory stays unarchived!
    let err_ar = app
        .archive(ArchiveInput {
            memory_id: s2.memory_id.as_str().into(),
            expected_version: Some(s2.version_id.as_str().into()),
            expected_state: stale_archive_state,
            reason: "confirm old R1".into(),
        })
        .await
        .unwrap_err();
    assert_eq!(err_ar.kind, AppErrorKind::DaemonError);
    assert_eq!(
        err_ar.code.as_deref(),
        Some(routes::error_codes::MEMORY_CHANGED)
    );
    assert_eq!(
        human_raw.status().await.unwrap().store.latest_seq,
        seq_after_r2
    );

    // Confirm R2 is still open and memory is not archived.
    let MemoryDetailOutcomeView::Found(det_still_r2) = app
        .memory_detail(MemoryDetailInput {
            memory_id: s2.memory_id.as_str().into(),
            version_id: None,
        })
        .await
        .unwrap()
    else {
        panic!("expected detail still showing R2");
    };
    assert_eq!(det_still_r2.archived_at, None);
    assert_eq!(
        det_still_r2
            .pending_archive_proposal
            .as_ref()
            .map(|p| p.review_id.as_str()),
        Some(r2_review_id.as_str())
    );

    let _ = tx.send(());
    server.await.unwrap();
}

/// Verify `batch_approve` forwards the caller's observed `expected_state` (never replacing it with
/// pre-read data) and treats 409 `memory_changed` as a definite per-item `Failed { code: "memory_changed" }`
/// while continuing to subsequent items.
#[tokio::test]
async fn batch_approve_forwards_observed_expected_state_and_409_continues_batch() {
    let (_tmp, paths) = short_temp_paths("sbapp-b409");
    fs::create_dir_all(paths.run_dir()).unwrap();
    let sock = paths.validated_daemon_socket().unwrap();
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();

    let router = Router::new()
        .route(
            routes::HELLO,
            get(|| async {
                Json(HelloResponse {
                    service: "b409-srv".into(),
                    version: "0.1.0".into(),
                    rpc_version: RPC_VERSION,
                    store_schema_version: 5,
                    sqlite_version: "3.51.3".into(),
                    pid: 1,
                })
            }),
        )
        .route(
            routes::HUMAN_REVIEW,
            post(|Json(req): Json<HumanReviewRequest>| async move {
                let mid = req.memory_id.unwrap();
                Json(HumanReviewResponse {
                    items: vec![fake_pending_item(mid.as_str(), "v-1", [0u8; 32])],
                    total: 1,
                    next_cursor: None,
                })
            }),
        )
        .route(
            routes::HUMAN_APPROVE,
            post(|Json(req): Json<HumanApproveRequest>| async move {
                assert!(
                    req.expected_state.is_some(),
                    "batch_approve must always send expected_state"
                );
                if req.memory_id.as_str() == "m-1" {
                    (
                        StatusCode::CONFLICT,
                        Json(ErrorEnvelope {
                            error: ErrorBody {
                                code: routes::error_codes::MEMORY_CHANGED.into(),
                                message: "memory state changed".into(),
                            },
                        }),
                    )
                        .into_response()
                } else {
                    Json(ApproveOutcome::Approved {
                        memory_id: req.memory_id,
                        version_id: req.version_id,
                        superseded_memory_id: None,
                        supersede_declined: false,
                        commit_seq: 2,
                    })
                    .into_response()
                }
            }),
        );

    let (tx, rx) = oneshot::channel::<()>();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                let _ = rx.await;
            })
            .await;
    });

    let app = SiltbedApp::with_clock(
        AppConfig::new(paths, false),
        Arc::new(ScriptedPresence::always(PresenceOutcome::Verified)),
        Arc::new(MockClock::new(1_000)),
    );

    let res = app
        .batch_approve(BatchApproveInput {
            items: vec![
                BatchApproveItemInput {
                    memory_id: "m-1".into(),
                    version_id: "v-1".into(),
                    content_hash: "00".repeat(32),
                    expected_state: expected_proposed("v-1"),
                },
                BatchApproveItemInput {
                    memory_id: "m-2".into(),
                    version_id: "v-1".into(),
                    content_hash: "00".repeat(32),
                    expected_state: expected_proposed("v-1"),
                },
            ],
            reason: None,
        })
        .await
        .unwrap();

    assert!(!res.stopped_on_unknown);
    assert!(matches!(
        res.results[0].result,
        BatchApproveItemStatus::Failed { ref code, .. }
            if code == routes::error_codes::MEMORY_CHANGED
    ));
    assert!(matches!(
        res.results[1].result,
        BatchApproveItemStatus::Approved { .. }
    ));

    let _ = tx.send(());
    srv.await.unwrap();
}
