#![allow(clippy::too_many_lines)]

//! Integration & unit tests for Phase 3 D2 in `siltbed-app` (§13.3, §13.4, §13.5):
//! - All 4 new reads (`list_sessions`, `session_events`, `session_memories`, `search`) enforce
//!   `require_terminal` (zero content when unverified, mid-read invalidation, no 5-min extension).
//! - End-to-end against real `BoundDaemon`: sessions/events/memories sanitization & `hidden_chars`,
//!   approving from `session_memories.pending` with `expected_state`, search routing
//!   (`PendingReviews` vs `Memories`), batch session-title enrichment, graceful fallback when
//!   `/v1/human/sessions` fails (or returns 404 on an older daemon), `RouteNotFound` mapping,
//!   and sanitized highlight computation (ASCII, camelCase, CJK bigrams, emoji, invisible chars).
//! - Zero online embedding egress: even with an `openai-compatible` provider configured and
//!   consented (including `include_events = true`), `SiltbedApp::search` opens ZERO connections
//!   and sends ZERO query bytes to the remote server.

use std::collections::HashSet;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use siltbed_api::agent::AgentClient;
use siltbed_core::api::agent::{AgentContext, AgentRememberRequest};
use siltbed_core::api::human::{
    AccessPolicy, HumanAccessSetRequest, HumanApproveRequest, HumanArchiveRequest,
    HumanEmbeddingConsentSetRequest, HumanRecallRequest,
};
use siltbed_core::api::memory::{ApproveOutcome, ArchiveOutcome, RememberOutcome};
use siltbed_core::api::rpc::{
    BootstrapProjectSelector, ErrorBody, ErrorEnvelope, HelloResponse, RPC_VERSION,
};
use siltbed_core::api::search::{
    EventHit, EventSessionRef, RecallHit, RecallHitItem, RecallOutcome, RecallResult,
};
use siltbed_core::embedding::{EmbedSpec, Pooling};
use siltbed_core::ids::{EventId, SessionId};
use siltbed_core::lexical::build_fts_query;
use siltbed_core::model::{
    AuthorKind, Category, Lifecycle, MatchQuality, Scope, Stance, TranscriptRole,
};
use siltbed_core::recall::Snippet;
use siltbed_daemon::{BoundDaemon, DaemonConfig, vendor_homes_from_home};
use siltbed_human_api::HumanClient;
use siltbed_rpc::routes;
use tokio::sync::{Notify, oneshot};

use crate::d2_types::{
    ListSessionsInput, SearchHitView, SearchInput, SearchLayerInput, SearchMemoryDestinationView,
    SearchSemanticModeView, SessionEventsInput, SessionEventsOutcomeView,
    SessionEventsPositionInput, SessionMemoriesInput, SessionMemoriesOutcomeView,
    SessionTitleSourceView, compute_sanitized_highlights,
};
use crate::error::AppErrorKind;
use crate::gate::{PRESENCE_WINDOW_MS, PresenceOutcome};
use crate::tests::{MockClock, ScriptedPresence, short_temp_paths};
use crate::types::{
    ApproveInput, ApproveOutcomeView, ExpectedMemoryStateInput, ExpectedSupersedeTargetInput,
    MemoryProjectFilterInput, PendingReviewItemView,
};
use crate::{AppConfig, SiltbedApp};

fn write_synthetic_claude_transcript(
    home: &Path,
    cwd: &str,
    session_id: &str,
    user_text: &str,
    assistant_text: &str,
) {
    let proj_dir = home.join(".claude").join("projects").join("synth-d2-proj");
    fs::create_dir_all(&proj_dir).unwrap();
    let l1 = serde_json::json!({
        "type": "user",
        "uuid": format!("u-{session_id}-1"),
        "sessionId": session_id,
        "timestamp": "2026-12-26T01:00:00.000Z",
        "cwd": cwd,
        "origin": { "kind": "human" },
        "message": { "role": "user", "content": user_text }
    });
    let l2 = serde_json::json!({
        "type": "assistant",
        "uuid": format!("a-{session_id}-2"),
        "sessionId": session_id,
        "timestamp": "2026-12-26T01:00:05.000Z",
        "cwd": cwd,
        "message": { "role": "assistant", "content": assistant_text }
    });
    fs::write(
        proj_dir.join(format!("{session_id}.jsonl")),
        format!("{l1}\n{l2}\n"),
    )
    .unwrap();
}

fn start_real_daemon(
    paths: &siltbed_core::paths::SiltbedPaths,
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

#[tokio::test]
async fn d2_four_reads_enforce_require_terminal_and_mid_read_invalidation() {
    let (tmp, paths) = short_temp_paths("sba2rt");
    let fake_home = tmp.path().join("home");
    let cwd = "/work/d2-rt";
    let native_sid = "11111111-1111-4111-8111-111111111111";
    write_synthetic_claude_transcript(
        &fake_home,
        cwd,
        native_sid,
        "Sensitive zircon_rt_token prompt from human.",
        "Assistant reply about zircon_rt_token.",
    );
    let (tx, handle) = start_real_daemon(&paths, Some(&fake_home), 1_798_246_900_000);

    let human = HumanClient::new(paths.clone());
    let agent = AgentClient::new(paths.clone());
    let _ = human.scan().await.unwrap();

    // Seed a memory so session_memories and search both have content.
    let RememberOutcome::Written { .. } = agent
        .remember(&AgentRememberRequest {
            context: AgentContext {
                provider: "claude_code".into(),
                native_session_id: Some(native_sid.into()),
                t3_thread_id: None,
                cwd: Some(cwd.into()),
                git_remote: None,
                git_common_dir: None,
                git_branch: None,
            },
            scope: Scope::Project,
            project: BootstrapProjectSelector::Current,
            lifecycle: Lifecycle::Durable,
            topic_key: None,
            memory_id: None,
            expected_version: None,
            supersedes_memory_id: None,
            category: Category::Fact,
            stance: Stance::Affirmed,
            title: "Secret zircon_rt_token title".into(),
            body: "Secret zircon_rt_token body".into(),
            reason: "reason".into(),
            quote: None,
            refs: Vec::new(),
            confidence: 1.0,
            valid_from: None,
            valid_to: None,
            expires_at: None,
            idempotency_key: None,
        })
        .await
        .unwrap()
    else {
        panic!("expected written");
    };

    let sess_id = human
        .sessions(&siltbed_core::api::human::HumanSessionsRequest::default())
        .await
        .unwrap()
        .items[0]
        .session_id
        .as_str()
        .to_string();

    // Enable `require_terminal = true`.
    human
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
        presence,
        clock.clone(),
    );

    // While unverified, ALL 4 new reads MUST return PresenceRequired with zero content!
    for err in [
        app.list_sessions(ListSessionsInput::default())
            .await
            .unwrap_err(),
        app.session_events(SessionEventsInput {
            session_id: sess_id.clone(),
            position: SessionEventsPositionInput::Start,
            only_human: false,
            limit: Some(10),
        })
        .await
        .unwrap_err(),
        app.session_memories(SessionMemoriesInput {
            session_id: sess_id.clone(),
            limit: Some(10),
            cursor: None,
        })
        .await
        .unwrap_err(),
        app.search(SearchInput {
            query: "zircon_rt_token".into(),
            layer: SearchLayerInput::All,
            project: MemoryProjectFilterInput::All,
            after: None,
            before: None,
            include_human_only_states: true,
            cursor: None,
        })
        .await
        .unwrap_err(),
    ] {
        assert_eq!(err.kind, AppErrorKind::PresenceRequired);
        assert!(!err.message.contains("zircon_rt_token"));
    }

    // Verify presence -> all 4 succeed without extending the 5-minute window!
    app.verify_presence().await.unwrap();
    let initial_expiry = app.presence_status().expires_at.unwrap();
    clock.advance(60_000);

    let s_page = app
        .list_sessions(ListSessionsInput::default())
        .await
        .unwrap();
    assert_eq!(s_page.total, 1);
    let ev_out = app
        .session_events(SessionEventsInput {
            session_id: sess_id.clone(),
            position: SessionEventsPositionInput::Start,
            only_human: false,
            limit: Some(10),
        })
        .await
        .unwrap();
    assert!(matches!(ev_out, SessionEventsOutcomeView::Found(_)));
    let sm_out = app
        .session_memories(SessionMemoriesInput {
            session_id: sess_id.clone(),
            limit: Some(10),
            cursor: None,
        })
        .await
        .unwrap();
    assert!(matches!(sm_out, SessionMemoriesOutcomeView::Found(_)));
    let sr = app
        .search(SearchInput {
            query: "zircon_rt_token".into(),
            layer: SearchLayerInput::All,
            project: MemoryProjectFilterInput::All,
            after: None,
            before: None,
            include_human_only_states: true,
            cursor: None,
        })
        .await
        .unwrap();
    assert_ne!(sr.hits.len(), 0);

    // Reads must NOT have extended `expires_at`.
    assert_eq!(app.presence_status().expires_at, Some(initial_expiry));

    // Expire window -> all 4 blocked again.
    clock.advance(PRESENCE_WINDOW_MS);
    assert_eq!(
        app.list_sessions(ListSessionsInput::default())
            .await
            .unwrap_err()
            .kind,
        AppErrorKind::PresenceRequired
    );
    assert_eq!(
        app.search(SearchInput {
            query: "zircon_rt_token".into(),
            layer: SearchLayerInput::All,
            project: MemoryProjectFilterInput::All,
            after: None,
            before: None,
            include_human_only_states: true,
            cursor: None,
        })
        .await
        .unwrap_err()
        .kind,
        AppErrorKind::PresenceRequired
    );

    let _ = tx.send(());
    handle.await.unwrap();
}

#[tokio::test]
async fn d2_sessions_events_memories_and_search_end_to_end_and_older_daemon_fallback() {
    let (tmp, paths) = short_temp_paths("sba2e2e");
    let fake_home = tmp.path().join("home");
    let cwd = "/work/d2-e2e";
    let native_sid = "22222222-2222-4222-8222-222222222222";
    write_synthetic_claude_transcript(
        &fake_home,
        cwd,
        native_sid,
        "讨论\u{200b}数据库迁移以及 getUserId 的实现细节",
        "好的，我们来整理数据库迁移和 getUserId 规则。",
    );
    let (tx, handle) = start_real_daemon(&paths, Some(&fake_home), 1_798_246_900_000);

    let human = HumanClient::new(paths.clone());
    let agent = AgentClient::new(paths.clone());
    let _ = human.scan().await.unwrap();

    // 1. Proposed memory (should route to PendingReviews in search!).
    let RememberOutcome::Written { state: st_prop, .. } = agent
        .remember(&AgentRememberRequest {
            context: AgentContext {
                provider: "claude_code".into(),
                native_session_id: Some(native_sid.into()),
                t3_thread_id: None,
                cwd: Some(cwd.into()),
                git_remote: None,
                git_common_dir: None,
                git_branch: None,
            },
            scope: Scope::Project,
            project: BootstrapProjectSelector::Current,
            lifecycle: Lifecycle::Durable,
            topic_key: Some("db/migration-pending".into()),
            memory_id: None,
            expected_version: None,
            supersedes_memory_id: None,
            category: Category::Decision,
            stance: Stance::Affirmed,
            title: "数据库迁移待审规则".into(),
            body: "所有\u{200b}数据库迁移脚本必须单调递增。".into(),
            reason: "from conversation".into(),
            quote: None,
            refs: Vec::new(),
            confidence: 1.0,
            valid_from: None,
            valid_to: None,
            expires_at: None,
            idempotency_key: None,
        })
        .await
        .unwrap()
    else {
        panic!("expected written");
    };

    // 2. Approved active memory (should route to Memories in search!).
    let RememberOutcome::Written { state: st_eff, .. } = agent
        .remember(&AgentRememberRequest {
            context: AgentContext {
                provider: "claude_code".into(),
                native_session_id: Some(native_sid.into()),
                t3_thread_id: None,
                cwd: Some(cwd.into()),
                git_remote: None,
                git_common_dir: None,
                git_branch: None,
            },
            scope: Scope::Project,
            project: BootstrapProjectSelector::Current,
            lifecycle: Lifecycle::Durable,
            topic_key: Some("db/migration-active".into()),
            memory_id: None,
            expected_version: None,
            supersedes_memory_id: None,
            category: Category::Decision,
            stance: Stance::Affirmed,
            title: "数据库迁移生效规则".into(),
            body: "已生效的数据库迁移规范。".into(),
            reason: "confirmed".into(),
            quote: None,
            refs: Vec::new(),
            confidence: 1.0,
            valid_from: None,
            valid_to: None,
            expires_at: None,
            idempotency_key: None,
        })
        .await
        .unwrap()
    else {
        panic!("expected written");
    };
    let rev_all = human
        .review(&siltbed_core::api::human::HumanReviewRequest::default())
        .await
        .unwrap();
    let eff_rev = rev_all
        .items
        .iter()
        .find(|i| i.memory_id == st_eff.memory_id)
        .unwrap();
    assert!(matches!(
        human
            .approve(&HumanApproveRequest {
                memory_id: st_eff.memory_id.clone(),
                version_id: st_eff.version_id.clone(),
                content_hash: eff_rev.head_content_hash,
                supersede_decision: None,
                reason: None,
                expected_state: None,
            })
            .await
            .unwrap(),
        ApproveOutcome::Approved { .. }
    ));

    // 3. Archived proposed memory (with include_human_only_states=true, must route to Memories NOT PendingReviews!).
    let RememberOutcome::Written { state: st_arch, .. } = agent
        .remember(&AgentRememberRequest {
            context: AgentContext {
                provider: "claude_code".into(),
                native_session_id: Some(native_sid.into()),
                t3_thread_id: None,
                cwd: Some(cwd.into()),
                git_remote: None,
                git_common_dir: None,
                git_branch: None,
            },
            scope: Scope::Project,
            project: BootstrapProjectSelector::Current,
            lifecycle: Lifecycle::Durable,
            topic_key: None,
            memory_id: None,
            expected_version: None,
            supersedes_memory_id: None,
            category: Category::Fact,
            stance: Stance::Affirmed,
            title: "数据库迁移归档草稿".into(),
            body: "已归档的数据库迁移草稿。".into(),
            reason: "draft".into(),
            quote: None,
            refs: Vec::new(),
            confidence: 1.0,
            valid_from: None,
            valid_to: None,
            expires_at: None,
            idempotency_key: None,
        })
        .await
        .unwrap()
    else {
        panic!("expected written");
    };
    assert!(matches!(
        human
            .archive(&HumanArchiveRequest {
                memory_id: st_arch.memory_id.clone(),
                expected_version: None,
                reason: "drop".into(),
                expected_state: None,
            })
            .await
            .unwrap(),
        ArchiveOutcome::Archived { .. }
    ));

    let presence = Arc::new(ScriptedPresence::always(PresenceOutcome::Verified));
    let app = SiltbedApp::new(
        AppConfig::new(paths.clone(), false),
        presence,
        Arc::new(crate::UnavailableDirectoryPicker),
    );

    // `list_sessions` sanitizes fallback title & flags `hidden_chars`.
    let sessions = app
        .list_sessions(ListSessionsInput::default())
        .await
        .unwrap();
    assert_eq!(sessions.total, 1);
    let sess = &sessions.items[0];
    assert_eq!(sess.title_source, SessionTitleSourceView::FirstHuman);
    assert!(
        sess.hidden_chars,
        "invisible U+200B in fallback title must set hidden_chars"
    );
    assert!(!sess.title.as_deref().unwrap().contains('\u{200b}'));
    assert_eq!(sess.memory_count, 3);
    assert_eq!(sess.pending_count, 1);

    // `session_events` sanitizes text & flags `hidden_chars`.
    let SessionEventsOutcomeView::Found(ev_page) = app
        .session_events(SessionEventsInput {
            session_id: sess.session_id.clone(),
            position: SessionEventsPositionInput::Start,
            only_human: false,
            limit: Some(10),
        })
        .await
        .unwrap()
    else {
        panic!("expected events found");
    };
    assert!(ev_page.hidden_chars);
    assert!(ev_page.items[0].hidden_chars);
    assert!(!ev_page.items[0].text.contains('\u{200b}'));

    // `session_memories` sanitizes body, flags `hidden_chars`, and returns `pending` usable for `app.approve`.
    let SessionMemoriesOutcomeView::Found(sm_page) = app
        .session_memories(SessionMemoriesInput {
            session_id: sess.session_id.clone(),
            limit: Some(10),
            cursor: None,
        })
        .await
        .unwrap()
    else {
        panic!("expected session_memories found");
    };
    assert_eq!(sm_page.total, 3);
    assert_eq!(sm_page.pending_total, 1);
    let prop_sm = sm_page
        .items
        .iter()
        .find(|i| i.memory.memory_id == st_prop.memory_id.as_str())
        .unwrap();
    assert!(prop_sm.hidden_chars);
    assert!(!prop_sm.body.contains('\u{200b}'));
    let pending_view = prop_sm.pending.as_ref().unwrap().clone();

    // `search` returns both memories and events with session titles, destinations, and sanitized highlights!
    let sr = app
        .search(SearchInput {
            query: "  数据库迁移  ".into(),
            layer: SearchLayerInput::All,
            project: MemoryProjectFilterInput::All,
            after: None,
            before: None,
            include_human_only_states: true,
            cursor: None,
        })
        .await
        .unwrap();
    assert_eq!(sr.semantic_mode, SearchSemanticModeView::Disabled);
    assert!(!sr.index_lagging);

    let mut saw_prop_dest = false;
    let mut saw_eff_dest = false;
    let mut saw_arch_dest = false;
    let mut saw_event_with_title = false;
    for hit in &sr.hits {
        match hit {
            SearchHitView::Memory(m) => {
                if m.memory_id == st_prop.memory_id.as_str() {
                    assert_eq!(m.destination, SearchMemoryDestinationView::PendingReviews);
                    assert!(m.hidden_chars);
                    assert!(!m.snippet.contains('\u{200b}'));
                    assert_ne!(m.highlights.len(), 0);
                    for sp in &m.highlights {
                        let sub: String = m
                            .snippet
                            .chars()
                            .skip(sp.char_start)
                            .take(sp.char_end - sp.char_start)
                            .collect();
                        assert_eq!(sub, "数据库迁移");
                    }
                    saw_prop_dest = true;
                } else if m.memory_id == st_eff.memory_id.as_str() {
                    assert_eq!(m.destination, SearchMemoryDestinationView::Memories);
                    saw_eff_dest = true;
                } else if m.memory_id == st_arch.memory_id.as_str() {
                    assert_eq!(m.destination, SearchMemoryDestinationView::Memories);
                    saw_arch_dest = true;
                }
            }
            SearchHitView::Event(e) => {
                assert_ne!(e.sessions.len(), 0);
                assert_eq!(e.sessions[0].session_id, sess.session_id);
                assert_eq!(
                    e.sessions[0].session_title_source,
                    SessionTitleSourceView::FirstHuman
                );
                assert!(e.sessions[0].session_title.is_some());
                assert_ne!(e.highlights.len(), 0);
                for sp in &e.highlights {
                    let sub: String = e
                        .snippet
                        .chars()
                        .skip(sp.char_start)
                        .take(sp.char_end - sp.char_start)
                        .collect();
                    assert_eq!(sub, "数据库迁移");
                }
                saw_event_with_title = true;
            }
        }
    }
    assert!(saw_prop_dest && saw_eff_dest && saw_arch_dest && saw_event_with_title);

    // Approve directly using `expected_state` constructed from `session_memories.pending`!
    let approved = app
        .approve(ApproveInput {
            memory_id: pending_view.memory_id.clone(),
            version_id: pending_view.head_version_id.clone(),
            content_hash: pending_view.head_content_hash.clone(),
            expected_state: expected_from_review(&pending_view),
            supersede_decision: None,
            reason: None,
        })
        .await
        .unwrap();
    assert!(matches!(approved, ApproveOutcomeView::Approved { .. }));
    let sessions_after = app
        .list_sessions(ListSessionsInput::default())
        .await
        .unwrap();
    assert_eq!(sessions_after.items[0].pending_count, 0);

    // Query validation errors never leak the query string!
    let secret_query = format!("secret_leak_{}", "x".repeat(600));
    let err_long = app
        .search(SearchInput {
            query: secret_query.clone(),
            layer: SearchLayerInput::All,
            project: MemoryProjectFilterInput::All,
            after: None,
            before: None,
            include_human_only_states: false,
            cursor: None,
        })
        .await
        .unwrap_err();
    assert_eq!(err_long.kind, AppErrorKind::InvalidRequest);
    assert!(!err_long.message.contains("secret_leak_"));

    let err_empty = app
        .search(SearchInput {
            query: "   \n\t ".into(),
            layer: SearchLayerInput::All,
            project: MemoryProjectFilterInput::All,
            after: None,
            before: None,
            include_human_only_states: false,
            cursor: None,
        })
        .await
        .unwrap_err();
    assert_eq!(err_empty.kind, AppErrorKind::InvalidRequest);

    let _ = tx.send(());
    handle.await.unwrap();

    // Fake older daemon (same RPC_VERSION, missing `/v1/human/sessions`, `/v1/human/session_events`,
    // `/v1/human/session_memories` -> returns 404 `not_found`, while `/v1/human/recall` succeeds).
    let (_tmp_old, old_paths) = short_temp_paths("sba2old");
    fs::create_dir_all(old_paths.run_dir()).unwrap();
    let std_listener = UnixListener::bind(old_paths.daemon_socket()).unwrap();
    std_listener.set_nonblocking(true).unwrap();
    let listener = tokio::net::UnixListener::from_std(std_listener).unwrap();
    let ready_notify = Arc::new(Notify::new());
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
                    pid: 999,
                })
            }),
        )
        .route(
            routes::HUMAN_ACCESS,
            post(|| async { Json(AccessPolicy::default_full()) }),
        )
        .route(
            routes::HUMAN_RECALL,
            post(|Json(_req): Json<HumanRecallRequest>| async {
                Json(RecallOutcome::Ok(RecallResult {
                    hits: vec![RecallHit {
                        item: RecallHitItem::Event(EventHit {
                            event_id: EventId::from_raw("ev-old-1"),
                            sessions: vec![EventSessionRef {
                                session_id: SessionId::from_raw("sess-old-1"),
                                provider: "claude_code".into(),
                                native_session_id: "nat-old-1".into(),
                                project_id: None,
                                ordinal: 0,
                            }],
                            role: TranscriptRole::User,
                            author_kind: AuthorKind::Human,
                            occurred_at: Some(1_000),
                            recorded_at: 1_000,
                            snippet: Snippet {
                                text: "legacy recall hit alpha".into(),
                                char_start: 0,
                                char_end: 23,
                            },
                        }),
                        score: 0.9,
                        coverage: 1.0,
                    }],
                    match_quality: Some(MatchQuality::Strong),
                    next_cursor: None,
                    index_lag: 2,
                    project_id: None,
                    semantic: Some(true),
                }))
            }),
        )
        .fallback(|| async {
            (
                StatusCode::NOT_FOUND,
                Json(ErrorEnvelope {
                    error: ErrorBody {
                        code: routes::error_codes::NOT_FOUND.into(),
                        message: "not found".into(),
                    },
                }),
            )
                .into_response()
        })
        .with_state(ready_notify);

    let (old_tx, old_rx) = oneshot::channel::<()>();
    let old_server = tokio::spawn(async move {
        let _ = axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                let _ = old_rx.await;
            })
            .await;
    });

    let old_app = SiltbedApp::new(
        AppConfig::new(old_paths.clone(), false),
        Arc::new(ScriptedPresence::always(PresenceOutcome::Verified)),
        Arc::new(crate::UnavailableDirectoryPicker),
    );

    // Missing D2 routes return `RouteNotFound`!
    assert_eq!(
        old_app
            .list_sessions(ListSessionsInput::default())
            .await
            .unwrap_err()
            .kind,
        AppErrorKind::RouteNotFound
    );
    assert_eq!(
        old_app
            .session_events(SessionEventsInput {
                session_id: "sess-old-1".into(),
                position: SessionEventsPositionInput::Start,
                only_human: false,
                limit: None,
            })
            .await
            .unwrap_err()
            .kind,
        AppErrorKind::RouteNotFound
    );
    assert_eq!(
        old_app
            .session_memories(SessionMemoriesInput {
                session_id: "sess-old-1".into(),
                limit: None,
                cursor: None,
            })
            .await
            .unwrap_err()
            .kind,
        AppErrorKind::RouteNotFound
    );

    // Search still succeeds even though `/v1/human/sessions` returned 404 (title left empty)!
    let old_sr = old_app
        .search(SearchInput {
            query: "alpha".into(),
            layer: SearchLayerInput::All,
            project: MemoryProjectFilterInput::All,
            after: None,
            before: None,
            include_human_only_states: false,
            cursor: None,
        })
        .await
        .unwrap();
    assert_eq!(old_sr.semantic_mode, SearchSemanticModeView::Merged);
    assert!(old_sr.index_lagging);
    assert_eq!(old_sr.index_lag, 2);
    assert_eq!(old_sr.hits.len(), 1);
    let SearchHitView::Event(ref ev) = old_sr.hits[0] else {
        panic!("expected event hit");
    };
    assert_eq!(ev.sessions[0].session_title, None);
    assert_eq!(
        ev.sessions[0].session_title_source,
        SessionTitleSourceView::None
    );

    let _ = old_tx.send(());
    old_server.await.unwrap();
}

#[test]
fn d2_sanitized_highlight_recomputation_edges() {
    let highlights_for = |query: &str, raw_snippet: &str| -> Vec<String> {
        let clean = crate::sanitize::sanitize_for_display(raw_snippet).text;
        let terms: HashSet<_> = build_fts_query(query)
            .map(|q| q.terms.into_iter().map(|t| (t.column, t.term)).collect())
            .unwrap_or_default();
        let spans = compute_sanitized_highlights(&clean, &terms);
        spans
            .into_iter()
            .map(|s| {
                clean
                    .chars()
                    .skip(s.char_start)
                    .take(s.char_end - s.char_start)
                    .collect()
            })
            .collect()
    };

    // Invisible char before word: offset recomputed cleanly on sanitized text!
    assert_eq!(
        highlights_for("deploy", "🚀 \u{200b}deploy now"),
        vec!["deploy"]
    );
    // camelCase sub-token highlight.
    assert_eq!(highlights_for("user", "call getUserId()"), vec!["User"]);
    // CJK bigram merge.
    assert_eq!(
        highlights_for("数据库", "修改\u{200b}数据库配置"),
        vec!["数据库"]
    );
    // Single CJK char.
    assert_eq!(highlights_for("锁", "记忆锁定状态"), vec!["锁"]);
    // Invisible char splitting a word so sanitized text merges into a different token:
    // does NOT guess or highlight wrong characters!
    assert_eq!(
        highlights_for("foo", "x\u{200b}foo\u{200b}y"),
        Vec::<String>::new()
    );
    // Semantic-only snippet with zero matching terms -> empty highlights.
    assert_eq!(
        highlights_for("database", "completely unrelated words"),
        Vec::<String>::new()
    );
}

struct CountingFakeEmbedServer {
    base_url: String,
    connections: Arc<AtomicUsize>,
    received_bytes: Arc<std::sync::Mutex<Vec<u8>>>,
    stop: Arc<AtomicBool>,
    addr: std::net::SocketAddr,
    thread: Option<thread::JoinHandle<()>>,
}

impl CountingFakeEmbedServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let connections = Arc::new(AtomicUsize::new(0));
        let received_bytes = Arc::new(std::sync::Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));

        let c_conn = Arc::clone(&connections);
        let c_recv = Arc::clone(&received_bytes);
        let c_stop = Arc::clone(&stop);

        let thread = thread::spawn(move || {
            while !c_stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        if c_stop.load(Ordering::Acquire) {
                            break;
                        }
                        c_conn.fetch_add(1, Ordering::SeqCst);
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = Vec::new();
                        let mut tmp = [0u8; 4096];
                        let mut hdr_end = None;
                        let mut content_len = 0usize;
                        loop {
                            match stream.read(&mut tmp) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => {
                                    buf.extend_from_slice(&tmp[..n]);
                                    if hdr_end.is_none()
                                        && let Some(pos) =
                                            buf.windows(4).position(|w| w == b"\r\n\r\n")
                                    {
                                        hdr_end = Some(pos + 4);
                                        let hdr = String::from_utf8_lossy(&buf[..pos]);
                                        for line in hdr.lines() {
                                            if let Some((k, v)) = line.split_once(':')
                                                && k.eq_ignore_ascii_case("content-length")
                                            {
                                                content_len = v.trim().parse().unwrap_or(0);
                                            }
                                        }
                                    }
                                    if let Some(end) = hdr_end
                                        && buf.len() >= end + content_len
                                    {
                                        break;
                                    }
                                }
                            }
                        }
                        c_recv.lock().unwrap().extend_from_slice(&buf);
                        let body = hdr_end.map_or(&[][..], |end| &buf[end..]);
                        let count = serde_json::from_slice::<serde_json::Value>(body)
                            .ok()
                            .and_then(|v| v["input"].as_array().map(Vec::len))
                            .unwrap_or(1);
                        let data: Vec<serde_json::Value> = (0..count)
                            .map(|idx| {
                                serde_json::json!({
                                    "index": idx,
                                    "embedding": [1.0, 0.0, 0.0, 0.0]
                                })
                            })
                            .collect();
                        let resp_body = serde_json::json!({ "data": data }).to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            resp_body.len(),
                            resp_body
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            base_url: format!("http://{addr}/v1"),
            connections,
            received_bytes,
            stop,
            addr,
            thread: Some(thread),
        }
    }

    fn connection_count(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }

    fn received_string(&self) -> String {
        String::from_utf8_lossy(&self.received_bytes.lock().unwrap()).into_owned()
    }
}

impl Drop for CountingFakeEmbedServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.addr);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

/// §13.3: Even when an online `openai-compatible` embedding provider is configured AND remote
/// consent (including `include_events = true`) is granted for the project, `SiltbedApp::search`
/// MUST NEVER send `caller`, MUST open ZERO connections for queries, MUST send ZERO query bytes,
/// and MUST report `SearchSemanticModeView::KeywordFallback`.
#[tokio::test]
async fn d2_search_with_consented_online_embedding_provider_has_zero_egress() {
    let (tmp, paths) = short_temp_paths("sba2egr");
    let fake_home = tmp.path().join("home");
    let cwd = "/work/d2-egress";
    let server = CountingFakeEmbedServer::start();

    // Write `config.toml` enabling an online `openai-compatible` provider.
    fs::create_dir_all(paths.root()).unwrap();
    fs::set_permissions(paths.root(), fs::Permissions::from_mode(0o700)).unwrap();
    let config_toml = format!(
        r#"version = 1

[retrieval]
embedding = "test-remote"

[embedding.test-remote]
kind = "openai-compatible"
base_url = "{}"
model = "test-embed-v1"
dimensions = 4
min_similarity = 0.5
"#,
        server.base_url
    );
    let cfg_path = paths.root().join("config.toml");
    fs::write(&cfg_path, config_toml).unwrap();
    fs::set_permissions(&cfg_path, fs::Permissions::from_mode(0o600)).unwrap();

    let native_sid = "33333333-3333-4333-8333-333333333333";
    write_synthetic_claude_transcript(
        &fake_home,
        cwd,
        native_sid,
        "Notes about obsidian_egress_guard design.",
        "Confirmed obsidian_egress_guard behavior.",
    );

    let (tx, handle) = start_real_daemon(&paths, Some(&fake_home), 1_798_246_900_000);
    let human = HumanClient::new(paths.clone());
    let agent = AgentClient::new(paths.clone());

    let _ = human.scan().await.unwrap();
    let RememberOutcome::Written { state, .. } = agent
        .remember(&AgentRememberRequest {
            context: AgentContext {
                provider: "claude_code".into(),
                native_session_id: Some(native_sid.into()),
                t3_thread_id: None,
                cwd: Some(cwd.into()),
                git_remote: None,
                git_common_dir: None,
                git_branch: None,
            },
            scope: Scope::Project,
            project: BootstrapProjectSelector::Current,
            lifecycle: Lifecycle::Durable,
            topic_key: None,
            memory_id: None,
            expected_version: None,
            supersedes_memory_id: None,
            category: Category::Fact,
            stance: Stance::Affirmed,
            title: "Obsidian egress guard".into(),
            body: "Documenting obsidian_egress_guard rules.".into(),
            reason: "egress test".into(),
            quote: None,
            refs: Vec::new(),
            confidence: 1.0,
            valid_from: None,
            valid_to: None,
            expires_at: None,
            idempotency_key: None,
        })
        .await
        .unwrap()
    else {
        panic!("expected written");
    };
    let rev = human
        .review(&siltbed_core::api::human::HumanReviewRequest::default())
        .await
        .unwrap();
    let item = rev
        .items
        .iter()
        .find(|i| i.memory_id == state.memory_id)
        .unwrap();
    let project_id = item.project_id.clone().expect("project_id");
    assert!(matches!(
        human
            .approve(&HumanApproveRequest {
                memory_id: state.memory_id.clone(),
                version_id: state.version_id.clone(),
                content_hash: item.head_content_hash,
                supersede_decision: None,
                reason: None,
                expected_state: None,
            })
            .await
            .unwrap(),
        ApproveOutcome::Approved { .. }
    ));

    // Grant full remote consent (including `include_events = true`) for this project!
    let spec = EmbedSpec {
        provider: format!("openai-compatible:{}", server.base_url),
        model: "test-embed-v1".into(),
        revision: String::new(),
        dimensions: 4,
        max_tokens: 8192,
        query_prefix: String::new(),
        document_prefix: String::new(),
        pooling: Pooling::Provider,
    };
    let _ = human
        .embedding_consent_set(&HumanEmbeddingConsentSetRequest {
            spec_id: spec.id(),
            endpoint: server.base_url.clone(),
            model: "test-embed-v1".into(),
            project_ids: vec![project_id.clone()],
            include_events: true,
            expected_revision: Some(0),
        })
        .await
        .unwrap();

    // Wait briefly until background embedding has settled (all pending memories/events computed
    // and remote consent active) so any subsequent connection could ONLY come from our search!
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let emb = human.embedding().await.unwrap();
        if emb.remote.as_ref().is_some_and(|r| r.consented)
            && emb.pending_memories == 0
            && emb.pending_events == 0
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for background embedding: {emb:?}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let conns_before = server.connection_count();
    let app = SiltbedApp::new(
        AppConfig::new(paths.clone(), false),
        Arc::new(ScriptedPresence::always(PresenceOutcome::Verified)),
        Arc::new(crate::UnavailableDirectoryPicker),
    );

    // Search with both a direct keyword query (must return hits!) and a query carrying a unique
    // sentinel across multiple filter modes: ZERO connections & ZERO query bytes may leave!
    for (layer, project) in [
        (SearchLayerInput::All, MemoryProjectFilterInput::All),
        (
            SearchLayerInput::Memories,
            MemoryProjectFilterInput::Project(project_id.as_str().to_string()),
        ),
        (
            SearchLayerInput::Conversations,
            MemoryProjectFilterInput::Project(project_id.as_str().to_string()),
        ),
    ] {
        let res = app
            .search(SearchInput {
                query: "obsidian_egress_guard".into(),
                layer,
                project: project.clone(),
                after: None,
                before: None,
                include_human_only_states: false,
                cursor: None,
            })
            .await
            .unwrap();
        assert_eq!(
            res.semantic_mode,
            SearchSemanticModeView::KeywordFallback,
            "desktop search with online provider must fall back to keywords only"
        );
        assert_ne!(
            res.hits.len(),
            0,
            "keyword hits must still be returned for {layer:?}"
        );

        let sentinel_res = app
            .search(SearchInput {
                query: "UNIQUE_QUERY_NEVER_SEND_9941".into(),
                layer,
                project,
                after: None,
                before: None,
                include_human_only_states: false,
                cursor: None,
            })
            .await
            .unwrap();
        assert_eq!(
            sentinel_res.semantic_mode,
            SearchSemanticModeView::KeywordFallback
        );
    }

    // ZERO new TCP connections AND ZERO query bytes reached the remote embedding server!
    assert_eq!(
        server.connection_count(),
        conns_before,
        "desktop search MUST NOT open any connection to online embedding provider"
    );
    let received = server.received_string();
    assert!(
        !received.contains("UNIQUE_QUERY_NEVER_SEND_9941"),
        "desktop search query text leaked to online embedding server!"
    );

    let _ = tx.send(());
    handle.await.unwrap();
}

#[test]
fn next_text_from_counts_raw_characters_even_when_display_text_is_shorter() {
    let raw = "a\u{200b}\u{1f600}中";
    let item = siltbed_core::api::human::SessionEventItem {
        event_id: EventId::from_raw("e"),
        ordinal: 0,
        role: siltbed_core::model::TranscriptRole::Assistant,
        author_kind: siltbed_core::model::AuthorKind::Agent,
        occurred_at: None,
        text: raw.into(),
        text_from: 4000,
        total_chars: 9000,
        inherited: false,
        own_words: None,
    };
    let view = crate::SessionEventItemView::from(item.clone());
    assert!(view.text.chars().count() < raw.chars().count());
    assert_eq!(view.next_text_from, Some(4004));

    let last = siltbed_core::api::human::SessionEventItem {
        total_chars: 4004,
        ..item
    };
    assert_eq!(crate::SessionEventItemView::from(last).next_text_from, None);
}

#[test]
fn session_event_item_view_sanitizes_own_words_and_propagates_hidden_chars() {
    use crate::{
        AddedKindView, OwnWordsPartView, OwnWordsView, SessionEventItemView, SessionEventsPageView,
    };
    use siltbed_core::api::human::{
        AddedKind, OwnWords, OwnWordsPart, SessionEventItem, SessionEventsPage,
    };

    let item = SessionEventItem {
        event_id: EventId::from_raw("ev-ow-hide"),
        ordinal: 0,
        role: siltbed_core::model::TranscriptRole::User,
        author_kind: siltbed_core::model::AuthorKind::Human,
        occurred_at: Some(1_700_000_000_000),
        // Clean prefix in first 4000 chars, while hidden char appears ONLY in own_words!
        text: "T".repeat(4_000),
        text_from: 0,
        total_chars: 6_050,
        inherited: false,
        own_words: Some(OwnWords {
            parts: vec![
                OwnWordsPart::Added {
                    kind: AddedKind::T3,
                    chars: 6_000,
                },
                OwnWordsPart::Text {
                    text: "请保留\u{200b}UTF-8\n和制表\t符".into(),
                    char_start: Some(6_000),
                    char_end: Some(6_014),
                },
                OwnWordsPart::Added {
                    kind: AddedKind::Pasted,
                    chars: 32,
                },
                OwnWordsPart::Text {
                    text: "第二段干净文字".into(),
                    char_start: Some(6_046),
                    char_end: Some(6_053),
                },
                OwnWordsPart::Added {
                    kind: AddedKind::Tool,
                    chars: 18,
                },
            ],
            truncated: true,
        }),
    };

    let view = SessionEventItemView::from(item.clone());
    assert!(
        view.hidden_chars,
        "hidden_chars in own_words must set item.hidden_chars"
    );
    assert_eq!(
        view.own_words,
        Some(OwnWordsView {
            parts: vec![
                OwnWordsPartView::Added {
                    kind: AddedKindView::T3,
                    chars: 6_000,
                },
                OwnWordsPartView::Text {
                    text: "请保留UTF-8\n和制表 符".into(),
                    char_start: Some(6_000),
                    char_end: Some(6_014),
                    hidden_chars: true,
                },
                OwnWordsPartView::Added {
                    kind: AddedKindView::Pasted,
                    chars: 32,
                },
                OwnWordsPartView::Text {
                    text: "第二段干净文字".into(),
                    char_start: Some(6_046),
                    char_end: Some(6_053),
                    hidden_chars: false,
                },
                OwnWordsPartView::Added {
                    kind: AddedKindView::Tool,
                    chars: 18,
                },
            ],
            truncated: true,
        })
    );

    // Newlines and tabs alone in own_words must NOT set hidden_chars (§11.3).
    let clean_item = SessionEventItem {
        own_words: Some(OwnWords {
            parts: vec![
                OwnWordsPart::Added {
                    kind: AddedKind::T3,
                    chars: 100,
                },
                OwnWordsPart::Text {
                    text: "第一行\n\t第二行".into(),
                    char_start: Some(100),
                    char_end: Some(108),
                },
            ],
            truncated: false,
        }),
        ..item.clone()
    };
    let clean_view = SessionEventItemView::from(clean_item);
    assert!(!clean_view.hidden_chars);
    assert_eq!(
        clean_view.own_words.as_ref().unwrap().parts[1],
        OwnWordsPartView::Text {
            text: "第一行\n 第二行".into(),
            char_start: Some(100),
            char_end: Some(108),
            hidden_chars: false,
        }
    );

    let page_view = SessionEventsPageView::from(SessionEventsPage {
        items: vec![item],
        total: 1,
        human_total: 1,
        has_before: false,
        has_after: false,
    });
    assert!(page_view.hidden_chars);
}

#[tokio::test]
async fn session_events_handles_older_daemon_without_own_words_field() {
    let (_tmp_old, old_paths) = short_temp_paths("sba2ow");
    fs::create_dir_all(old_paths.run_dir()).unwrap();
    let std_listener = UnixListener::bind(old_paths.daemon_socket()).unwrap();
    std_listener.set_nonblocking(true).unwrap();
    let listener = tokio::net::UnixListener::from_std(std_listener).unwrap();
    let router = Router::new()
        .route(
            routes::HELLO,
            get(|| async {
                Json(HelloResponse {
                    service: "siltbed-memoryd".into(),
                    version: "0.1.0-pre-own-words".into(),
                    rpc_version: RPC_VERSION,
                    store_schema_version: 5,
                    sqlite_version: "3.51.3".into(),
                    pid: 1001,
                })
            }),
        )
        .route(
            routes::HUMAN_ACCESS,
            post(|| async { Json(AccessPolicy::default_full()) }),
        )
        .route(
            routes::HUMAN_SESSION_EVENTS,
            post(|| async {
                Json(serde_json::json!({
                    "outcome": "found",
                    "detail": {
                        "items": [{
                            "event_id": "ev-old-no-ow",
                            "ordinal": 0,
                            "role": "user",
                            "author_kind": "human",
                            "occurred_at": 1_700_000_000_000_i64,
                            "text": "旧版守护进程返回的消息",
                            "text_from": 0,
                            "total_chars": 11,
                            "inherited": false
                        }],
                        "total": 1,
                        "human_total": 1,
                        "has_before": false,
                        "has_after": false
                    }
                }))
            }),
        );

    let (tx, rx) = oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                let _ = rx.await;
            })
            .await;
    });

    let app = SiltbedApp::new(
        AppConfig::new(old_paths, false),
        Arc::new(ScriptedPresence::always(PresenceOutcome::Verified)),
        Arc::new(crate::UnavailableDirectoryPicker),
    );
    let outcome = app
        .session_events(SessionEventsInput {
            session_id: "sess-old".into(),
            position: SessionEventsPositionInput::Start,
            only_human: false,
            limit: Some(10),
        })
        .await
        .expect("older daemon response without own_words must succeed");

    let crate::SessionEventsOutcomeView::Found(page) = outcome else {
        panic!("expected Found");
    };
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].text, "旧版守护进程返回的消息");
    assert_eq!(page.items[0].own_words, None);

    let _ = tx.send(());
    server.await.unwrap();
}

#[test]
fn search_event_hit_view_carries_snippet_char_start_and_char_end() {
    use crate::SearchHitView;
    use siltbed_core::api::search::{
        EventHit, EventSessionRef, RecallHit, RecallHitItem, RecallResult,
    };
    use siltbed_core::ids::SessionId;
    use siltbed_core::model::{AuthorKind, MatchQuality, TranscriptRole};
    use siltbed_core::recall::Snippet;
    use std::collections::HashMap;

    let hit = EventHit {
        event_id: EventId::from_raw("ev-search-pos"),
        sessions: vec![EventSessionRef {
            session_id: SessionId::from_raw("ses-1"),
            provider: "claude_code".into(),
            native_session_id: "nat-1".into(),
            project_id: None,
            ordinal: 2,
        }],
        role: TranscriptRole::User,
        author_kind: AuthorKind::Human,
        occurred_at: Some(1_700_000_000_000),
        recorded_at: 1_700_000_000_000,
        snippet: Snippet {
            text: "导出文件统一用 UTF-8".into(),
            char_start: 120,
            char_end: 132,
        },
    };
    let result = RecallResult {
        hits: vec![RecallHit {
            item: RecallHitItem::Event(hit),
            score: 0.9,
            coverage: 1.0,
        }],
        match_quality: Some(MatchQuality::Strong),
        next_cursor: None,
        index_lag: 0,
        project_id: None,
        semantic: Some(false),
    };
    let view = crate::d2_types::SearchResultView::from_recall(result, "UTF-8", &HashMap::new());
    let SearchHitView::Event(ev_view) = &view.hits[0] else {
        panic!("expected event hit");
    };
    assert_eq!(ev_view.char_start, 120);
    assert_eq!(ev_view.char_end, 132);
}

#[test]
fn session_event_item_view_separates_text_hidden_chars_from_own_words_hidden_chars() {
    use crate::d2_types::{OwnWordsPartView, SessionEventItemView};
    use siltbed_core::api::human::SessionEventItem;
    use siltbed_core::model::{AuthorKind, TranscriptRole};
    use siltbed_core::own_words::{AddedKind, OwnWords, OwnWordsPart};

    // Scenario 2 (§15.6.1): chunk 0 (`text`) is completely clean, while a zero-width character
    // lives at char 4041 inside `own_words` -> `text_hidden_chars` MUST be false while total
    // `hidden_chars` stays true for the top-level notice banner.
    let item = SessionEventItem {
        event_id: EventId::from_raw("ev-zwc-4041"),
        ordinal: 0,
        role: TranscriptRole::User,
        author_kind: AuthorKind::Human,
        occurred_at: Some(1_700_000_000_000),
        text: "<pasted_content>以后统一使用 UTF-8。</pasted_content>\n以后统一使用  UTF-8。".into(),
        text_from: 0,
        total_chars: 4100,
        inherited: false,
        own_words: Some(OwnWords {
            parts: vec![
                OwnWordsPart::Added {
                    kind: AddedKind::Pasted,
                    chars: 45,
                },
                OwnWordsPart::Text {
                    text: "以后统一使用  UTF-8。".into(),
                    char_start: Some(46),
                    char_end: Some(59),
                },
                OwnWordsPart::Text {
                    text: "补充说明\u{200B}末尾".into(),
                    char_start: Some(4037),
                    char_end: Some(4044),
                },
            ],
            truncated: false,
        }),
    };
    let view = SessionEventItemView::from(item);
    assert!(!view.text_hidden_chars);
    assert!(view.hidden_chars);
    let parts = &view.own_words.as_ref().expect("own_words").parts;
    assert!(matches!(
        &parts[1],
        OwnWordsPartView::Text {
            hidden_chars: false,
            ..
        }
    ));
    assert!(matches!(
        &parts[2],
        OwnWordsPartView::Text {
            hidden_chars: true,
            ..
        }
    ));
}

#[test]
fn search_event_hit_view_separates_snippet_hidden_chars_from_session_title_hidden_chars() {
    use crate::d2_types::{ResolvedSessionTitle, SearchResultView};
    use crate::{SearchHitView, SessionTitleSourceView};
    use siltbed_core::api::search::{
        EventHit, EventSessionRef, RecallHit, RecallHitItem, RecallResult,
    };
    use siltbed_core::ids::SessionId;
    use siltbed_core::model::{AuthorKind, MatchQuality, TranscriptRole};
    use siltbed_core::recall::Snippet;
    use std::collections::HashMap;

    // Scenario 6 (§15.6.1): session title had invisible chars sanitized (`hidden_chars: true`),
    // while the matched event snippet itself is completely clean (`snippet_hidden_chars: false`).
    let hit = EventHit {
        event_id: EventId::from_raw("ev-clean-snippet"),
        sessions: vec![EventSessionRef {
            session_id: SessionId::from_raw("ses-dirty-title"),
            provider: "claude_code".into(),
            native_session_id: "nat-dirty".into(),
            project_id: None,
            ordinal: 0,
        }],
        role: TranscriptRole::User,
        author_kind: AuthorKind::Human,
        occurred_at: Some(1_700_000_000_000),
        recorded_at: 1_700_000_000_000,
        snippet: Snippet {
            text: "请改成无 BOM 的 UTF-8".into(),
            char_start: 60,
            char_end: 74,
        },
    };
    let result = RecallResult {
        hits: vec![RecallHit {
            item: RecallHitItem::Event(hit),
            score: 0.9,
            coverage: 1.0,
        }],
        match_quality: Some(MatchQuality::Strong),
        next_cursor: None,
        index_lag: 0,
        project_id: None,
        semantic: Some(false),
    };
    let mut titles = HashMap::new();
    titles.insert(
        "ses-dirty-title".to_string(),
        ResolvedSessionTitle {
            title: Some("带隐藏字符的标题".into()),
            title_source: SessionTitleSourceView::Native,
            hidden_chars: true,
        },
    );
    let view = SearchResultView::from_recall(result, "UTF-8", &titles);
    let SearchHitView::Event(ev_view) = &view.hits[0] else {
        panic!("expected event hit");
    };
    assert!(!ev_view.snippet_hidden_chars);
    assert!(ev_view.hidden_chars);
    assert!(ev_view.sessions[0].hidden_chars);
}
