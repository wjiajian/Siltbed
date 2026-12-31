#![allow(clippy::too_many_lines)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use siltbed_api::agent::AgentClient;
use siltbed_core::api::agent::{
    AgentArchiveRequest, AgentBootstrapRequest, AgentContext, AgentOpenRequest, AgentRecallRequest,
    AgentRememberRequest,
};
use siltbed_core::api::backup::BackupOutcome;
use siltbed_core::api::human::{
    AccessPolicy, DaemonStatus, EmbeddingStatus, HumanApproveRequest, HumanArchiveRequest,
    HumanBackupRequest, HumanBackupResponse, HumanBootstrapRequest, HumanDismissArchiveRequest,
    HumanDismissRequest, HumanDismissSessionRequest, HumanOpenRequest, HumanPinRequest,
    HumanPurgePlanRequest, HumanPurgePlanResponse, HumanPurgeRequest, HumanPurgeResponse,
    HumanReflectConsentSetRequest, HumanReflectConsentSetSource, HumanReflectRequest,
    HumanReflectResponse, HumanReflectRunResponse, HumanRestoreRequest, HumanReviewRequest,
    HumanReviewResponse, HumanRevokeRequest, HumanUnpinRequest, MemoryImportSummary, ReflectStatus,
    ScanReport,
};
use siltbed_core::api::limits::MAX_RESPONSE_BODY_BYTES;
use siltbed_core::api::memory::{
    ApproveOutcome, ArchiveOutcome, BatchDismissOutcome, DismissArchiveOutcome, DismissOutcome,
    PinOutcome, RememberOutcome, RestoreOutcome, RevokeOutcome, UnpinOutcome,
};
use siltbed_core::api::purge::{PurgeOutcome, PurgePlanOutcome, PurgeTarget};
use siltbed_core::api::read::StoreStatus;
use siltbed_core::api::rpc::{
    BootstrapProjectSelector, BootstrapResponse, EmptyRequest, ErrorBody, ErrorEnvelope,
    HelloResponse, OpenOutcome, OpenTarget, RPC_VERSION, ReadProjectSelector, ShutdownRequest,
    ShutdownResponse,
};
use siltbed_core::api::search::{RecallOutcome, RecallRequest, RecallResult};
use siltbed_core::api::undo::{
    HumanUndoSessionPlanRequest, HumanUndoSessionRequest, UndoSessionOutcome,
    UndoSessionPlanOutcome,
};
use siltbed_core::ids::{MemoryId, ProjectId, VersionId};
use siltbed_core::model::{Category, Lifecycle, Scope, Stance};
use siltbed_core::paths::SiltbedPaths;
use siltbed_core::recall::RecallLayer;
use siltbed_core::reflect::{
    ReflectConsent, ReflectConsentSource, ReflectConsentState, ReflectEngineKind,
};
use siltbed_rpc::{ApiError, routes};
use tokio::sync::oneshot;

use crate::HumanClient;

fn short_temp_paths() -> (tempfile::TempDir, SiltbedPaths) {
    let dir = tempfile::Builder::new()
        .prefix("sbapi")
        .tempdir_in("/tmp")
        .expect("create short /tmp dir for macOS UDS limit");
    std::fs::create_dir_all(dir.path().join("run")).unwrap();
    let paths = SiltbedPaths::from_root(dir.path());
    (dir, paths)
}

#[derive(Clone)]
struct FakeState {
    rpc_version: u32,
    hello_hits: Arc<AtomicUsize>,
    shutdown_hits: Arc<AtomicUsize>,
    slow_delay: Duration,
}

fn start_fake_server(
    paths: &SiltbedPaths,
    state: FakeState,
) -> (oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
    let sock = paths.validated_daemon_socket().unwrap();
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();

    let app = Router::new()
        .route(
            routes::HELLO,
            get(|State(st): State<FakeState>, headers: HeaderMap| async move {
                assert_eq!(
                    headers
                        .get(http::header::HOST)
                        .and_then(|v| v.to_str().ok()),
                    Some("localhost")
                );
                assert!(!headers.contains_key(http::header::ORIGIN));
                st.hello_hits.fetch_add(1, Ordering::SeqCst);
                Json(HelloResponse {
                    service: "fake-memoryd".to_string(),
                    version: "0.1.0-test".to_string(),
                    rpc_version: st.rpc_version,
                    store_schema_version: 1,
                    sqlite_version: "3.51.3".to_string(),
                    pid: std::process::id(),
                })
            }),
        )
        .route(
            routes::SHUTDOWN,
            post(
                |State(st): State<FakeState>, Json(_req): Json<ShutdownRequest>| async move {
                    st.shutdown_hits.fetch_add(1, Ordering::SeqCst);
                    Json(ShutdownResponse { accepted: true })
                },
            ),
        )
        .route(
            routes::AGENT_BOOTSTRAP,
            post(|Json(req): Json<AgentBootstrapRequest>| async move {
                Json(BootstrapResponse {
                    text: format!("<siltbed_memory>{}</siltbed_memory>", req.context.provider),
                    project_id: None,
                    estimated_tokens: 10,
                })
            }),
        )
        .route(
            routes::AGENT_RECALL,
            post(|Json(_req): Json<AgentRecallRequest>| async move {
                Json(RecallOutcome::Ok(RecallResult {
                    hits: vec![],
                    match_quality: None,
                    next_cursor: None,
                    index_lag: 0,
                    project_id: None,
                    semantic: None,
                }))
            }),
        )
        .route(
            routes::AGENT_OPEN,
            post(|Json(_req): Json<AgentOpenRequest>| async move {
                Json(OpenOutcome::MemoryNotFound)
            }),
        )
        .route(
            routes::AGENT_REMEMBER,
            post(|Json(_req): Json<AgentRememberRequest>| async move {
                Json(RememberOutcome::NotFound)
            }),
        )
        .route(
            routes::AGENT_ARCHIVE,
            post(|Json(_req): Json<AgentArchiveRequest>| async move {
                Json(ArchiveOutcome::AlreadyArchived)
            }),
        )
        .route(
            routes::HUMAN_REVIEW,
            post(|Json(_req): Json<HumanReviewRequest>| async move {
                Json(HumanReviewResponse {
                    items: vec![],
                    total: 0,
                    next_cursor: None,
                })
            }),
        )
        .route(
            routes::HUMAN_APPROVE,
            post(|Json(_req): Json<HumanApproveRequest>| async move {
                Json(ApproveOutcome::NotFound)
            }),
        )
        .route(
            routes::HUMAN_DISMISS,
            post(|Json(_req): Json<HumanDismissRequest>| async move {
                Json(DismissOutcome::NotFound)
            }),
        )
        .route(
            routes::HUMAN_DISMISS_SESSION,
            post(|Json(_req): Json<HumanDismissSessionRequest>| async move {
                Json(BatchDismissOutcome::Completed {
                    dismissed_count: 0,
                    memory_ids: vec![],
                    superseded_memories: vec![],
                    commit_seq: None,
                })
            }),
        )
        .route(
            routes::HUMAN_UNDO_SESSION_PLAN,
            post(|Json(_req): Json<HumanUndoSessionPlanRequest>| async move {
                Json(UndoSessionPlanOutcome::NothingToUndo { skipped: vec![] })
            }),
        )
        .route(
            routes::HUMAN_UNDO_SESSION,
            post(|Json(_req): Json<HumanUndoSessionRequest>| async move {
                Json(UndoSessionOutcome::NothingToUndo { skipped: vec![] })
            }),
        )
        .route(
            routes::HUMAN_REVOKE,
            post(|Json(_req): Json<HumanRevokeRequest>| async move {
                Json(RevokeOutcome::NoEffectiveVersion)
            }),
        )
        .route(
            routes::HUMAN_ARCHIVE,
            post(|Json(_req): Json<HumanArchiveRequest>| async move {
                Json(ArchiveOutcome::AlreadyArchived)
            }),
        )
        .route(
            routes::HUMAN_RESTORE,
            post(|Json(_req): Json<HumanRestoreRequest>| async move {
                Json(RestoreOutcome::NotArchivedOrSuperseded)
            }),
        )
        .route(
            routes::HUMAN_PIN,
            post(|Json(_req): Json<HumanPinRequest>| async move {
                Json(PinOutcome::AlreadyPinned)
            }),
        )
        .route(
            routes::HUMAN_UNPIN,
            post(|Json(_req): Json<HumanUnpinRequest>| async move {
                Json(UnpinOutcome::NotPinned)
            }),
        )
        .route(
            routes::HUMAN_DISMISS_ARCHIVE,
            post(|Json(_req): Json<HumanDismissArchiveRequest>| async move {
                Json(DismissArchiveOutcome::NoPendingArchiveProposal)
            }),
        )
        .route(
            routes::HUMAN_RECALL,
            post(|Json(_req): Json<RecallRequest>| async move {
                Json(RecallOutcome::Ok(RecallResult {
                    hits: vec![],
                    match_quality: None,
                    next_cursor: None,
                    index_lag: 0,
                    project_id: None,
                    semantic: None,
                }))
            }),
        )
        .route(
            routes::HUMAN_OPEN,
            post(|Json(_req): Json<HumanOpenRequest>| async move {
                Json(OpenOutcome::VersionNotFound)
            }),
        )
        .route(
            routes::HUMAN_BOOTSTRAP,
            post(
                |State(st): State<FakeState>, Json(_req): Json<HumanBootstrapRequest>| async move {
                    if !st.slow_delay.is_zero() {
                        tokio::time::sleep(st.slow_delay).await;
                    }
                    Json(BootstrapResponse {
                        text: String::new(),
                        project_id: None,
                        estimated_tokens: 0,
                    })
                },
            ),
        )
        .route(
            routes::HUMAN_PURGE_PLAN,
            post(|Json(_req): Json<HumanPurgePlanRequest>| async move {
                Json(HumanPurgePlanResponse {
                    outcome: PurgePlanOutcome::NotFound,
                    events_sharing_text: None,
                    token_binds_project_names: true,
                })
            }),
        )
        .route(
            routes::HUMAN_PURGE,
            post(
                |State(st): State<FakeState>, Json(_req): Json<HumanPurgeRequest>| async move {
                    if !st.slow_delay.is_zero() {
                        tokio::time::sleep(st.slow_delay).await;
                    }
                    Json(HumanPurgeResponse {
                        outcome: PurgeOutcome::NotFound,
                        cleanup: None,
                    })
                },
            ),
        )
        .route(
            routes::HUMAN_STATUS,
            post(|Json(_req): Json<EmptyRequest>| async move {
                Json(DaemonStatus {
                    version: "0.1.0-test".to_string(),
                    rpc_version: RPC_VERSION,
                    pid: std::process::id(),
                    store: StoreStatus {
                        sources: 0,
                        sessions: 0,
                        events: 0,
                        active_memories: 0,
                        pending_reviews: 0,
                        issues: vec![],
                        latest_seq: 0,
                        verified_seq: 0,
                        purge_cleanup_pending: false,
                    },
                    index_ready: true,
                    index_applied_seq: Some(0),
                    index_lag: Some(0),
                    writes_halted_reason: None,
                    source_errors: vec![],
                    projects: vec![],
                    memory_imports: MemoryImportSummary::default(),
                    access_policy: Some(AccessPolicy::default_full()),
                    embedding: Some(EmbeddingStatus::off()),
                })
            }),
        )
        .route(
            routes::HUMAN_EMBEDDING,
            post(|Json(_req): Json<EmptyRequest>| async move { Json(EmbeddingStatus::off()) }),
        )
        .route(
            routes::HUMAN_EMBEDDING_RELOAD,
            post(|Json(_req): Json<EmptyRequest>| async move { Json(EmbeddingStatus::off()) }),
        )
        .route(
            routes::HUMAN_REFLECT,
            post(|Json(_req): Json<HumanReflectRequest>| async move {
                Json(HumanReflectResponse {
                    status: ReflectStatus::off(0),
                    preview: None,
                })
            }),
        )
        .route(
            routes::HUMAN_REFLECT_CONSENT_SET,
            post(|Json(req): Json<HumanReflectConsentSetRequest>| async move {
                Json(ReflectConsent {
                    revision: 1,
                    granted_at: 1_000,
                    include_backlog: req.include_backlog,
                    sources: req
                        .sources
                        .into_iter()
                        .map(|s| ReflectConsentSource {
                            provider: s.provider,
                            engine_id: s.engine_id,
                            engine_kind: ReflectEngineKind::ClaudeCode,
                            destination: "claude".into(),
                            model: "default".into(),
                        })
                        .collect(),
                    allowed_projects: req.project_ids,
                })
            }),
        )
        .route(
            routes::HUMAN_REFLECT_CONSENT_REVOKE,
            post(|Json(_req): Json<EmptyRequest>| async move {
                Json(ReflectConsentState {
                    active: None,
                    revision: 2,
                })
            }),
        )
        .route(
            routes::HUMAN_REFLECT_RUN,
            post(|Json(_req): Json<EmptyRequest>| async move {
                Json(HumanReflectRunResponse {
                    accepted: false,
                    status: ReflectStatus::off(2),
                })
            }),
        )
        .route(
            routes::HUMAN_REFLECT_RELOAD,
            post(|Json(_req): Json<EmptyRequest>| async move { Json(ReflectStatus::off(2)) }),
        )
        .route(
            routes::HUMAN_BACKUP,
            post(
                |State(st): State<FakeState>, Json(_req): Json<HumanBackupRequest>| async move {
                    if !st.slow_delay.is_zero() {
                        tokio::time::sleep(st.slow_delay).await;
                    }
                    Json(HumanBackupResponse {
                        outcome: BackupOutcome::SourceCorrupt,
                        rotated: None,
                    })
                },
            ),
        )
        .route(
            routes::HUMAN_SCAN,
            post(
                |State(st): State<FakeState>, Json(_req): Json<EmptyRequest>| async move {
                    if !st.slow_delay.is_zero() {
                        tokio::time::sleep(st.slow_delay).await;
                    }
                    Json(ScanReport {
                        sources_scanned: 1,
                        batches_ingested: 2,
                        attributions_updated: 0,
                        verifications_run: 1,
                        source_errors: vec![],
                        memory_imports: MemoryImportSummary::default(),
                    })
                },
            ),
        )
        .route(
            routes::HUMAN_SHUTDOWN,
            post(|Json(_req): Json<EmptyRequest>| async move {
                Json(ShutdownResponse { accepted: true })
            }),
        )
        .with_state(state);

    let (tx, rx) = oneshot::channel::<()>();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = rx.await;
            })
            .await;
    });
    (tx, handle)
}

fn sample_ctx() -> AgentContext {
    AgentContext {
        provider: "claude_code".to_string(),
        native_session_id: Some("sess-1".to_string()),
        t3_thread_id: None,
        cwd: Some("/tmp/proj".to_string()),
        git_remote: None,
        git_common_dir: None,
        git_branch: Some("main".to_string()),
    }
}

#[tokio::test]
async fn agent_and_human_clients_cover_all_routes_and_verify_version_once() {
    let (_tmp, paths) = short_temp_paths();
    let hello_hits = Arc::new(AtomicUsize::new(0));
    let state = FakeState {
        rpc_version: RPC_VERSION,
        hello_hits: Arc::clone(&hello_hits),
        shutdown_hits: Arc::new(AtomicUsize::new(0)),
        slow_delay: Duration::ZERO,
    };
    let (tx, server) = start_fake_server(&paths, state);

    let agent = AgentClient::new(paths.clone());
    let bs = agent
        .bootstrap(&AgentBootstrapRequest {
            context: sample_ctx(),
            project: BootstrapProjectSelector::Current,
            token_budget: Some(800),
        })
        .await
        .unwrap();
    assert_eq!(bs.text, "<siltbed_memory>claude_code</siltbed_memory>");
    assert_eq!(
        agent
            .recall(&AgentRecallRequest {
                context: sample_ctx(),
                queries: vec!["wal".to_string()],
                layer: RecallLayer::All,
                project: ReadProjectSelector::All,
                after: None,
                before: None,
                as_of: None,
                include_current_session: false,
                limit: 10,
                cursor: None,
                caller: None,
            })
            .await
            .unwrap(),
        RecallOutcome::Ok(RecallResult {
            hits: vec![],
            match_quality: None,
            next_cursor: None,
            index_lag: 0,
            project_id: None,
            semantic: None,
        })
    );
    assert_eq!(
        agent
            .open(&AgentOpenRequest {
                context: sample_ctx(),
                target: OpenTarget::Memory {
                    memory_id: MemoryId::from_raw("m-1"),
                    version_id: None,
                },
            })
            .await
            .unwrap(),
        OpenOutcome::MemoryNotFound
    );
    assert_eq!(
        agent
            .remember(&AgentRememberRequest {
                context: sample_ctx(),
                scope: Scope::Global,
                project: BootstrapProjectSelector::Global,
                lifecycle: Lifecycle::Durable,
                topic_key: None,
                memory_id: None,
                expected_version: None,
                supersedes_memory_id: None,
                category: Category::Fact,
                stance: Stance::Affirmed,
                title: "t".to_string(),
                body: "b".to_string(),
                reason: "r".to_string(),
                quote: None,
                refs: vec![],
                confidence: 1.0,
                valid_from: None,
                valid_to: None,
                expires_at: None,
                idempotency_key: None,
            })
            .await
            .unwrap(),
        RememberOutcome::NotFound
    );
    assert_eq!(
        agent
            .archive(&AgentArchiveRequest {
                context: sample_ctx(),
                memory_id: MemoryId::from_raw("m-1"),
                expected_version: Some(VersionId::from_raw("v-1")),
                reason: "done".to_string(),
            })
            .await
            .unwrap(),
        ArchiveOutcome::AlreadyArchived
    );
    // Five calls on one AgentClient instance must trigger only ONE /v1/hello handshake.
    assert_eq!(hello_hits.load(Ordering::SeqCst), 1);

    let human = HumanClient::new(paths.clone());
    assert_eq!(
        human
            .review(&HumanReviewRequest::default())
            .await
            .unwrap()
            .total,
        0
    );
    assert_eq!(
        human
            .approve(&HumanApproveRequest {
                memory_id: MemoryId::from_raw("m-1"),
                version_id: VersionId::from_raw("v-1"),
                content_hash: [0u8; 32],
                supersede_decision: None,
                reason: None,
                expected_state: None,
            })
            .await
            .unwrap(),
        ApproveOutcome::NotFound
    );
    assert_eq!(
        human
            .dismiss(&HumanDismissRequest {
                memory_id: MemoryId::from_raw("m-1"),
                version_id: VersionId::from_raw("v-1"),
                reason: None,
                expected_state: None,
            })
            .await
            .unwrap(),
        DismissOutcome::NotFound
    );
    assert!(matches!(
        human
            .dismiss_session(&HumanDismissSessionRequest {
                provider: "claude_code".to_string(),
                native_session_id: "s-1".to_string(),
                reason: None,
            })
            .await
            .unwrap(),
        BatchDismissOutcome::Completed {
            dismissed_count: 0,
            ..
        }
    ));
    assert_eq!(
        human
            .undo_session_plan(&HumanUndoSessionPlanRequest {
                provider: "claude_code".to_string(),
                native_session_id: "s-1".to_string(),
            })
            .await
            .unwrap(),
        UndoSessionPlanOutcome::NothingToUndo { skipped: vec![] }
    );
    assert_eq!(
        human
            .undo_session(&HumanUndoSessionRequest {
                provider: "claude_code".to_string(),
                native_session_id: "s-1".to_string(),
                plan_token: "00".repeat(32),
                reason: None,
            })
            .await
            .unwrap(),
        UndoSessionOutcome::NothingToUndo { skipped: vec![] }
    );
    assert_eq!(
        human
            .revoke(&HumanRevokeRequest {
                memory_id: MemoryId::from_raw("m-1"),
                reason: None,
                expected_state: None,
            })
            .await
            .unwrap(),
        RevokeOutcome::NoEffectiveVersion
    );
    assert_eq!(
        human
            .archive(&HumanArchiveRequest {
                memory_id: MemoryId::from_raw("m-1"),
                expected_version: None,
                reason: "done".to_string(),
                expected_state: None,
            })
            .await
            .unwrap(),
        ArchiveOutcome::AlreadyArchived
    );
    assert_eq!(
        human
            .restore(&HumanRestoreRequest {
                memory_id: MemoryId::from_raw("m-1"),
                reason: None,
                expected_state: None,
            })
            .await
            .unwrap(),
        RestoreOutcome::NotArchivedOrSuperseded
    );
    assert_eq!(
        human
            .pin(&HumanPinRequest {
                memory_id: MemoryId::from_raw("m-1"),
                reason: None,
                expected_state: None,
            })
            .await
            .unwrap(),
        PinOutcome::AlreadyPinned
    );
    assert_eq!(
        human
            .unpin(&HumanUnpinRequest {
                memory_id: MemoryId::from_raw("m-1"),
                reason: None,
                expected_state: None,
            })
            .await
            .unwrap(),
        UnpinOutcome::NotPinned
    );
    assert_eq!(
        human
            .dismiss_archive(&HumanDismissArchiveRequest {
                memory_id: MemoryId::from_raw("m-1"),
                reason: None,
                expected_state: None,
            })
            .await
            .unwrap(),
        DismissArchiveOutcome::NoPendingArchiveProposal
    );
    assert!(matches!(
        human.recall(&RecallRequest::default()).await.unwrap(),
        RecallOutcome::Ok(_)
    ));
    assert_eq!(
        human
            .open(&HumanOpenRequest {
                target: OpenTarget::Memory {
                    memory_id: MemoryId::from_raw("m-1"),
                    version_id: None,
                },
                include_human_only_states: true,
            })
            .await
            .unwrap(),
        OpenOutcome::VersionNotFound
    );
    assert_eq!(
        human
            .bootstrap(&HumanBootstrapRequest {
                project_id: Some(ProjectId::from_raw("p-1")),
                token_budget: None,
            })
            .await
            .unwrap()
            .estimated_tokens,
        0
    );
    assert_eq!(
        human
            .purge_plan(&HumanPurgePlanRequest {
                target: PurgeTarget::Memory(MemoryId::from_raw("m-1")),
            })
            .await
            .unwrap()
            .outcome,
        PurgePlanOutcome::NotFound
    );
    assert_eq!(
        human
            .purge(&HumanPurgeRequest {
                target: PurgeTarget::Memory(MemoryId::from_raw("m-1")),
                plan_token: "00".repeat(32),
            })
            .await
            .unwrap()
            .outcome,
        PurgeOutcome::NotFound
    );
    assert!(human.status().await.unwrap().index_ready);
    assert_eq!(human.embedding().await.unwrap(), EmbeddingStatus::off());
    assert_eq!(
        human.embedding_reload().await.unwrap(),
        EmbeddingStatus::off()
    );
    assert_eq!(
        human
            .reflect(&HumanReflectRequest::default())
            .await
            .unwrap()
            .status,
        ReflectStatus::off(0)
    );
    assert_eq!(
        human
            .reflect_consent_set(&HumanReflectConsentSetRequest {
                sources: vec![HumanReflectConsentSetSource {
                    provider: siltbed_core::model::SourceProvider::ClaudeCode,
                    engine_id: "a".repeat(64),
                }],
                project_ids: vec![ProjectId::from_raw("p-1")],
                include_backlog: false,
                expected_revision: 0,
            })
            .await
            .unwrap()
            .revision,
        1
    );
    assert_eq!(human.reflect_consent_revoke().await.unwrap().revision, 2);
    assert!(!human.reflect_run().await.unwrap().accepted);
    assert_eq!(human.reflect_reload().await.unwrap(), ReflectStatus::off(2));
    assert_eq!(
        human
            .backup(&HumanBackupRequest::default())
            .await
            .unwrap()
            .outcome,
        BackupOutcome::SourceCorrupt
    );
    assert_eq!(human.scan().await.unwrap().sources_scanned, 1);
    assert!(human.shutdown().await.unwrap().accepted);

    // One handshake per client instance => 1 (agent) + 1 (human) = 2 total /v1/hello hits.
    assert_eq!(hello_hits.load(Ordering::SeqCst), 2);

    let _ = tx.send(());
    server.await.unwrap();
}

#[tokio::test]
async fn client_outdated_when_daemon_rpc_version_is_newer() {
    let (_tmp, paths) = short_temp_paths();
    let shutdown_hits = Arc::new(AtomicUsize::new(0));
    let state = FakeState {
        rpc_version: RPC_VERSION + 1,
        hello_hits: Arc::new(AtomicUsize::new(0)),
        shutdown_hits: Arc::clone(&shutdown_hits),
        slow_delay: Duration::ZERO,
    };
    let (tx, server) = start_fake_server(&paths, state);

    let client = AgentClient::new(paths.clone());
    let err = client.hello().await.unwrap_err();
    assert!(matches!(
        err,
        ApiError::ClientOutdated {
            client: RPC_VERSION,
            daemon,
        } if daemon == RPC_VERSION + 1
    ));
    assert_eq!(shutdown_hits.load(Ordering::SeqCst), 0);

    let _ = tx.send(());
    server.await.unwrap();
}

#[tokio::test]
async fn request_timeout_applies_to_normal_calls_but_not_purge_backup_scan() {
    let (_tmp, paths) = short_temp_paths();
    let state = FakeState {
        rpc_version: RPC_VERSION,
        hello_hits: Arc::new(AtomicUsize::new(0)),
        shutdown_hits: Arc::new(AtomicUsize::new(0)),
        slow_delay: Duration::from_millis(120),
    };
    let (tx, server) = start_fake_server(&paths, state);

    let client = HumanClient::new(paths.clone()).with_request_timeout(Duration::from_millis(50));
    // Complete handshake first (fast /v1/hello).
    client.hello().await.unwrap();

    // Bounded call times out.
    let err = client
        .bootstrap(&HumanBootstrapRequest::default())
        .await
        .unwrap_err();
    assert!(matches!(err, ApiError::Timeout { .. }));

    // Unlimited calls succeed despite exceeding `request_timeout`.
    assert_eq!(
        client
            .purge(&HumanPurgeRequest {
                target: PurgeTarget::Memory(MemoryId::from_raw("m-1")),
                plan_token: "00".repeat(32),
            })
            .await
            .unwrap()
            .outcome,
        PurgeOutcome::NotFound
    );
    assert_eq!(
        client
            .backup(&HumanBackupRequest::default())
            .await
            .unwrap()
            .outcome,
        BackupOutcome::SourceCorrupt
    );
    assert_eq!(client.scan().await.unwrap().sources_scanned, 1);

    let _ = tx.send(());
    server.await.unwrap();
}

#[tokio::test]
async fn rejects_oversized_response_remote_errors_and_does_not_follow_redirects() {
    let (_tmp, paths) = short_temp_paths();
    let sock = paths.validated_daemon_socket().unwrap();
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();

    let app = Router::new()
        .route(
            routes::HELLO,
            get(|| async {
                Json(HelloResponse {
                    service: "edge-server".to_string(),
                    version: "0.1.0".to_string(),
                    rpc_version: RPC_VERSION,
                    store_schema_version: 1,
                    sqlite_version: "3.51.3".to_string(),
                    pid: std::process::id(),
                })
            }),
        )
        .route(
            routes::AGENT_BOOTSTRAP,
            post(|| async {
                // Exceeds 8 MiB response body limit.
                "x".repeat(MAX_RESPONSE_BODY_BYTES + 1024)
            }),
        )
        .route(
            routes::AGENT_OPEN,
            post(|| async {
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(ErrorEnvelope {
                        error: ErrorBody {
                            code: routes::error_codes::INDEX_NOT_READY.to_string(),
                            message: "index is still catching up".to_string(),
                        },
                    }),
                )
                    .into_response()
            }),
        )
        .route(
            routes::AGENT_ARCHIVE,
            post(|| async {
                Response::builder()
                    .status(StatusCode::TEMPORARY_REDIRECT)
                    .header(http::header::LOCATION, routes::HELLO)
                    .body(axum::body::Body::empty())
                    .unwrap()
            }),
        );

    let (tx, rx) = oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = rx.await;
            })
            .await;
    });

    let client = AgentClient::new(paths.clone());

    let err = client
        .bootstrap(&AgentBootstrapRequest {
            context: sample_ctx(),
            project: BootstrapProjectSelector::Current,
            token_budget: None,
        })
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        ApiError::ResponseTooLarge {
            limit
        } if limit == MAX_RESPONSE_BODY_BYTES
    ));

    let err = client
        .open(&AgentOpenRequest {
            context: sample_ctx(),
            target: OpenTarget::Memory {
                memory_id: MemoryId::from_raw("m-1"),
                version_id: None,
            },
        })
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        ApiError::Remote {
            status: StatusCode::SERVICE_UNAVAILABLE,
            ref code,
            ref message,
        } if code == routes::error_codes::INDEX_NOT_READY && message == "index is still catching up"
    ));

    // Redirect must NOT be followed; surfaces as non-2xx Remote error.
    let err = client
        .archive(&AgentArchiveRequest {
            context: sample_ctx(),
            memory_id: MemoryId::from_raw("m-1"),
            expected_version: None,
            reason: "r".to_string(),
        })
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        ApiError::Remote {
            status: StatusCode::TEMPORARY_REDIRECT,
            ..
        }
    ));

    let _ = tx.send(());
    server.await.unwrap();
}

#[tokio::test]
async fn reconnect_after_connection_failure_rechecks_rpc_version() {
    let (_tmp, paths) = short_temp_paths();
    let sock = paths.validated_daemon_socket().unwrap();

    // 1. Start daemon v1 matching `RPC_VERSION`.
    let listener1 = tokio::net::UnixListener::bind(&sock).unwrap();
    let app1 = Router::new()
        .route(
            routes::HELLO,
            get(|| async {
                Json(HelloResponse {
                    service: "siltbed-memoryd".to_string(),
                    version: "0.1.0".to_string(),
                    rpc_version: RPC_VERSION,
                    store_schema_version: 1,
                    sqlite_version: "3.51.3".to_string(),
                    pid: 1001,
                })
            }),
        )
        .route(
            routes::AGENT_BOOTSTRAP,
            post(|| async {
                Json(BootstrapResponse {
                    text: String::new(),
                    project_id: None,
                    estimated_tokens: 0,
                })
            }),
        );
    let (tx1, rx1) = oneshot::channel::<()>();
    let server1 = tokio::spawn(async move {
        let _ = axum::serve(listener1, app1)
            .with_graceful_shutdown(async move {
                let _ = rx1.await;
            })
            .await;
    });

    let client = AgentClient::new(paths.clone());
    assert_eq!(client.hello().await.unwrap().pid, 1001);

    // 2. Stop daemon v1 and remove socket; the next call fails with DaemonUnavailable and must
    //    reset the cached handshake.
    let _ = tx1.send(());
    server1.await.unwrap();
    let _ = std::fs::remove_file(&sock);

    let req = AgentBootstrapRequest {
        context: sample_ctx(),
        project: BootstrapProjectSelector::Global,
        token_budget: None,
    };
    assert!(matches!(
        client.bootstrap(&req).await,
        Err(ApiError::DaemonUnavailable { .. })
    ));

    // 3. Start daemon v2 with a newer `rpc_version`. Reconnecting on the same client must re-check
    //    `rpc_version` and report `ClientOutdated`.
    let listener2 = tokio::net::UnixListener::bind(&sock).unwrap();
    let app2 = Router::new().route(
        routes::HELLO,
        get(|| async {
            Json(HelloResponse {
                service: "siltbed-memoryd".to_string(),
                version: "0.2.0".to_string(),
                rpc_version: RPC_VERSION + 1,
                store_schema_version: 1,
                sqlite_version: "3.51.3".to_string(),
                pid: 2002,
            })
        }),
    );
    let (tx2, rx2) = oneshot::channel::<()>();
    let server2 = tokio::spawn(async move {
        let _ = axum::serve(listener2, app2)
            .with_graceful_shutdown(async move {
                let _ = rx2.await;
            })
            .await;
    });

    let err = client.bootstrap(&req).await.unwrap_err();
    assert!(matches!(
        err,
        ApiError::ClientOutdated {
            client: c,
            daemon: d,
        } if c == RPC_VERSION && d == RPC_VERSION + 1
    ));

    let _ = tx2.send(());
    server2.await.unwrap();
}

#[tokio::test]
async fn spawn_retries_every_200ms_past_two_exits_until_deadline() {
    use std::os::unix::fs::PermissionsExt;

    let (tmp, paths) = short_temp_paths();
    let count_file = tmp.path().join("spawns.txt");
    let script_path = tmp.path().join("fake-silt.sh");
    // Fake executable that appends one line per spawn and exits immediately (simulating a
    // detached daemon that hit `AlreadyRunning` while an older daemon still held the lock).
    std::fs::write(
        &script_path,
        format!("#!/bin/sh\necho x >> '{}'\nexit 0\n", count_file.display()),
    )
    .unwrap();
    std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755)).unwrap();

    // Background task watches for >= 3 spawns (~450ms) and only then binds the UDS socket,
    // verifying the client kept respawning past the old 2-attempt cap.
    let sock = paths.validated_daemon_socket().unwrap();
    let watch_file = count_file.clone();
    let (tx, rx) = oneshot::channel::<()>();
    let binder = tokio::spawn(async move {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            let count = std::fs::read_to_string(&watch_file).map_or(0, |s| s.lines().count());
            if count >= 3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let app = Router::new().route(
            routes::HELLO,
            get(|| async {
                Json(HelloResponse {
                    service: "siltbed-memoryd".to_string(),
                    version: "0.1.0".to_string(),
                    rpc_version: RPC_VERSION,
                    store_schema_version: 1,
                    sqlite_version: "3.51.3".to_string(),
                    pid: 3003,
                })
            }),
        );
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = rx.await;
            })
            .await;
    });

    let client = AgentClient::new(paths.clone())
        .with_daemon_executable(script_path)
        .with_spawn_timeout(Duration::from_secs(3));
    let hello = client.hello().await.unwrap();
    assert_eq!(hello.pid, 3003);
    let spawns = std::fs::read_to_string(&count_file)
        .unwrap()
        .lines()
        .count();
    assert!(
        spawns >= 3,
        "expected >= 3 spawn attempts across 200ms intervals, got {spawns}"
    );

    let _ = tx.send(());
    binder.await.unwrap();
}

#[tokio::test]
async fn human_client_spawn_if_absent_launches_when_absent_and_never_replaces_old_daemon() {
    use std::os::unix::fs::PermissionsExt;

    // 1. Daemon absent -> `with_daemon_executable_if_absent` spawns executable and connects.
    let (tmp, paths) = short_temp_paths();
    let count_file = tmp.path().join("spawns.txt");
    let script_path = tmp.path().join("fake-silt.sh");
    std::fs::write(
        &script_path,
        format!("#!/bin/sh\necho x >> '{}'\nexit 0\n", count_file.display()),
    )
    .unwrap();
    std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755)).unwrap();

    let sock = paths.validated_daemon_socket().unwrap();
    let watch_file = count_file.clone();
    let (tx, rx) = oneshot::channel::<()>();
    let binder = tokio::spawn(async move {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            if watch_file.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let app = Router::new().route(
            routes::HELLO,
            get(|| async {
                Json(HelloResponse {
                    service: "siltbed-memoryd".to_string(),
                    version: "0.1.0".to_string(),
                    rpc_version: RPC_VERSION,
                    store_schema_version: 5,
                    sqlite_version: "3.51.3".to_string(),
                    pid: 4004,
                })
            }),
        );
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = rx.await;
            })
            .await;
    });

    let human = HumanClient::new(paths.clone())
        .with_daemon_executable_if_absent(script_path.clone())
        .with_spawn_timeout(Duration::from_secs(3));
    let hello = human.hello().await.unwrap();
    assert_eq!(hello.pid, 4004);
    assert!(count_file.exists());
    let _ = tx.send(());
    binder.await.unwrap();

    // 2. Running older daemon -> returns `DaemonOutdated`, sends ZERO `/v1/shutdown` requests!
    let (_tmp2, paths2) = short_temp_paths();
    let shutdown_hits = Arc::new(AtomicUsize::new(0));
    let (tx2, server2) = start_fake_server(
        &paths2,
        FakeState {
            rpc_version: RPC_VERSION - 1,
            hello_hits: Arc::new(AtomicUsize::new(0)),
            shutdown_hits: Arc::clone(&shutdown_hits),
            slow_delay: Duration::ZERO,
        },
    );
    let human_old = HumanClient::new(paths2)
        .with_daemon_executable_if_absent(script_path.clone())
        .with_spawn_timeout(Duration::from_secs(1));
    let err = human_old.hello().await.unwrap_err();
    assert!(matches!(
        err,
        ApiError::DaemonOutdated {
            client: RPC_VERSION,
            daemon,
        } if daemon == RPC_VERSION - 1
    ));
    assert_eq!(shutdown_hits.load(Ordering::SeqCst), 0);
    let _ = tx2.send(());
    server2.await.unwrap();

    // 3. Running newer daemon -> still returns `ClientOutdated`, sends ZERO `/v1/shutdown` requests!
    let (_tmp3, paths3) = short_temp_paths();
    let shutdown_hits3 = Arc::new(AtomicUsize::new(0));
    let (tx3, server3) = start_fake_server(
        &paths3,
        FakeState {
            rpc_version: RPC_VERSION + 1,
            hello_hits: Arc::new(AtomicUsize::new(0)),
            shutdown_hits: Arc::clone(&shutdown_hits3),
            slow_delay: Duration::ZERO,
        },
    );
    let human_new = HumanClient::new(paths3)
        .with_daemon_executable_if_absent(script_path)
        .with_spawn_timeout(Duration::from_secs(1));
    let err3 = human_new.hello().await.unwrap_err();
    assert!(matches!(
        err3,
        ApiError::ClientOutdated {
            client: RPC_VERSION,
            daemon,
        } if daemon == RPC_VERSION + 1
    ));
    assert_eq!(shutdown_hits3.load(Ordering::SeqCst), 0);
    let _ = tx3.send(());
    server3.await.unwrap();
}
