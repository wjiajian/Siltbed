#![cfg(unix)]
#![allow(clippy::too_many_lines)]

//! Daemon integration tests for Phase 3 D2 human routes (§13.2, §13.5):
//! - `POST /v1/human/sessions`, `POST /v1/human/session_events`, `POST /v1/human/session_memories`
//! - All three routes work identically across `Full`, `WriteOnly`, and `HumanOnly` access tiers
//! - `/v1/agent/{sessions,session_events,session_memories}` never exist (404 in `full`, 403 otherwise)
//! - Unknown fields return 400 `unknown_field`; invalid `session_ids` combinations / bounds return 400 `bad_request`
//! - Hard delete (`purge`) of memories, events, and sessions immediately reflects in all 3 routes

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Arc;

use siltbed_api::agent::AgentClient;
use siltbed_core::api::agent::{AgentContext, AgentRememberRequest};
use siltbed_core::api::human::{
    HumanAccessSetRequest, HumanPurgePlanRequest, HumanPurgeRequest, HumanSessionEventsRequest,
    HumanSessionMemoriesRequest, HumanSessionsRequest, SessionEventsOutcome, SessionEventsPosition,
    SessionMemoriesOutcome,
};
use siltbed_core::api::memory::RememberOutcome;
use siltbed_core::api::purge::{PurgeOutcome, PurgePlanOutcome, PurgeTarget};
use siltbed_core::api::rpc::BootstrapProjectSelector;
use siltbed_core::ingest::{NormalizedEvent, SourceCursor};
use siltbed_core::model::{
    AgentAccessMode, AuthorKind, Category, Lifecycle, OriginKind, Scope, Stance, TranscriptRole,
};
use siltbed_core::paths::SiltbedPaths;
use siltbed_daemon::{BoundDaemon, DaemonConfig};
use siltbed_human_api::HumanClient;
use siltbed_rpc::routes;
use siltbed_store::{EnsureProjectOutcome, IngestBatch, ProjectIdentity, SessionInput, TruthStore};
use tokio::sync::oneshot;

fn short_temp_paths(prefix: &str) -> (tempfile::TempDir, SiltbedPaths) {
    let dir = tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in("/tmp")
        .expect("create short /tmp dir for macOS UDS limit");
    let paths = SiltbedPaths::from_root(dir.path().join("r"));
    (dir, paths)
}

async fn raw_uds_post(sock: PathBuf, path: String, body: String) -> (u16, String) {
    tokio::task::spawn_blocking(move || {
        let mut stream = UnixStream::connect(&sock).expect("connect UDS");
        let req = format!(
            "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(req.as_bytes()).unwrap();
        let mut raw = String::new();
        stream.read_to_string(&mut raw).unwrap();
        let (head, resp_body) = raw.split_once("\r\n\r\n").unwrap();
        let status: u16 = head
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        (status, resp_body.to_string())
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn d2_routes_work_across_all_three_access_tiers_reject_bad_requests_and_reflect_purge() {
    let (_tmp, paths) = short_temp_paths("sbd2acc");
    let cwd = "/work/d2-project";

    // Seed project + parent/child sessions + events.
    let (session_id, event_id) = {
        let mut truth = TruthStore::open_or_init_at(&paths, 1_000).unwrap();
        let EnsureProjectOutcome::Resolved(proj) = truth
            .ensure_project(
                &ProjectIdentity {
                    cwd: Some(cwd.into()),
                    ..ProjectIdentity::default()
                },
                1_000,
            )
            .unwrap()
        else {
            panic!("expected project");
        };
        let batch = IngestBatch {
            provider: "claude_code".into(),
            locator: "/synthetic/d2.jsonl".into(),
            expected_cursor: None,
            next_cursor: SourceCursor {
                byte_offset: 128,
                item: 0,
            },
            fingerprint: None,
            parser_version: 1,
            author_rule_version: 1,
            file: None,
            reread: false,
            sessions: vec![SessionInput {
                native_session_id: "sess-d2".into(),
                parent_native_session_id: None,
                parent_from_t3: false,
                project_id: Some(proj.project_id),
                title: Some("D2 session".into()),
                cwd: Some(cwd.into()),
                vendor_meta: None,
                started_at: Some(1_000),
                last_event_at: Some(1_500),
            }],
            events: vec![
                NormalizedEvent {
                    provider: "claude_code".into(),
                    native_session_id: "sess-d2".into(),
                    native_event_id: Some("ev-d2-1".into()),
                    dedupe_key: "dk-d2-1".into(),
                    ordinal: 0,
                    role: TranscriptRole::User,
                    author_kind: AuthorKind::Human,
                    origin_kind: OriginKind::Direct,
                    author_basis: "user_message".into(),
                    text: "Please keep every module well-tested.".into(),
                    actions: Vec::new(),
                    quoted_spans: Vec::new(),
                    t3_quoted_spans: Vec::new(),
                    vendor_meta: serde_json::Value::Null,
                    occurred_at: Some(1_200),
                    parser_version: 1,
                    author_rule_version: 1,
                },
                NormalizedEvent {
                    provider: "claude_code".into(),
                    native_session_id: "sess-d2".into(),
                    native_event_id: Some("ev-d2-2".into()),
                    dedupe_key: "dk-d2-2".into(),
                    ordinal: 1,
                    role: TranscriptRole::Assistant,
                    author_kind: AuthorKind::Agent,
                    origin_kind: OriginKind::Direct,
                    author_basis: "assistant_message".into(),
                    text: "Understood, adding unit and integration tests.".into(),
                    actions: Vec::new(),
                    quoted_spans: Vec::new(),
                    t3_quoted_spans: Vec::new(),
                    vendor_meta: serde_json::Value::Null,
                    occurred_at: Some(1_500),
                    parser_version: 1,
                    author_rule_version: 1,
                },
            ],
            issues: Vec::new(),
        };
        let ev_id = match truth.ingest_batch(&batch, 1_500).unwrap() {
            siltbed_store::IngestOutcome::Applied(rep) => rep.affected_event_ids[0].clone(),
            other => panic!("unexpected ingest outcome: {other:?}"),
        };
        let listed = truth
            .list_sessions(&HumanSessionsRequest::default())
            .unwrap();
        assert_eq!(listed.items.len(), 1);
        (listed.items[0].session_id.clone(), ev_id)
    };

    let bound = BoundDaemon::bind_with_config(
        DaemonConfig::new(paths.clone()).with_clock(Arc::new(|| 2_000)),
    )
    .unwrap();
    let sock = bound.socket_path().to_path_buf();
    let (tx, rx) = oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        bound
            .serve_until(async move {
                let _ = rx.await;
            })
            .await
            .unwrap();
    });

    let agent = AgentClient::new(paths.clone());
    let human = HumanClient::new(paths.clone());

    // Remember one proposed memory in `sess-d2`.
    let RememberOutcome::Written { state, .. } = agent
        .remember(&AgentRememberRequest {
            context: AgentContext {
                provider: "claude_code".into(),
                native_session_id: Some("sess-d2".into()),
                t3_thread_id: None,
                cwd: Some(cwd.into()),
                git_remote: None,
                git_common_dir: None,
                git_branch: Some("main".into()),
            },
            scope: Scope::Project,
            project: BootstrapProjectSelector::Current,
            lifecycle: Lifecycle::Durable,
            topic_key: Some("testing/rule".into()),
            memory_id: None,
            expected_version: None,
            supersedes_memory_id: None,
            category: Category::Workflow,
            stance: Stance::Affirmed,
            title: "Keep modules well-tested".into(),
            body: "Every new module needs unit and integration tests.".into(),
            reason: "user preference".into(),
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
        panic!("expected Written");
    };
    let mid = state.memory_id;

    // 1. Unknown fields rejected with 400 `unknown_field` on all 3 new routes.
    for (route, payload) in [
        (routes::HUMAN_SESSIONS, r#"{"bogus":1}"#),
        (
            routes::HUMAN_SESSION_EVENTS,
            r#"{"session_id":"s1","bogus":1}"#,
        ),
        (
            routes::HUMAN_SESSION_MEMORIES,
            r#"{"session_id":"s1","bogus":1}"#,
        ),
    ] {
        let (status, body) = raw_uds_post(sock.clone(), route.into(), payload.into()).await;
        assert_eq!(status, 400, "{route} must reject unknown field: {body}");
        assert!(body.contains(routes::error_codes::UNKNOWN_FIELD));
    }

    // 2. Invalid `session_ids` requests rejected with 400 `bad_request`.
    let too_many_ids = serde_json::json!({
        "session_ids": (0..101).map(|i| format!("s-{i}")).collect::<Vec<_>>()
    })
    .to_string();
    for bad_payload in [
        r#"{"session_ids":[]}"#.to_string(),
        too_many_ids,
        r#"{"session_ids":["s1"],"provider":"claude_code"}"#.to_string(),
        r#"{"session_ids":["s1"],"limit":10}"#.to_string(),
        r#"{"session_ids":["s1"],"project":{"outcome":"all"}}"#.to_string(),
    ] {
        let (status, body) = raw_uds_post(
            sock.clone(),
            routes::HUMAN_SESSIONS.into(),
            bad_payload.clone(),
        )
        .await;
        assert_eq!(
            status, 400,
            "must reject invalid session_ids payload {bad_payload}: {body}"
        );
        assert!(body.contains(routes::error_codes::BAD_REQUEST));
    }

    // 3. All 3 new human routes succeed across Full, WriteOnly, and HumanOnly modes;
    //    `/v1/agent/{sessions,session_events,session_memories}` never exist!
    for mode in [
        AgentAccessMode::Full,
        AgentAccessMode::WriteOnly,
        AgentAccessMode::HumanOnly,
    ] {
        human
            .access_set(&HumanAccessSetRequest {
                agent_mode: Some(mode),
                require_terminal: None,
            })
            .await
            .unwrap();

        for path in [
            "/v1/agent/sessions",
            "/v1/agent/session_events",
            "/v1/agent/session_memories",
        ] {
            let (status, _) = raw_uds_post(sock.clone(), path.into(), "{}".into()).await;
            let expected = if mode == AgentAccessMode::Full {
                404
            } else {
                403
            };
            assert_eq!(status, expected, "{path} under {mode:?}");
        }

        let listed = human
            .sessions(&HumanSessionsRequest::default())
            .await
            .unwrap();
        assert_eq!(listed.total, 1);
        assert_eq!(listed.items[0].session_id, session_id);
        assert_eq!(listed.items[0].memory_count, 1);
        assert_eq!(listed.items[0].pending_count, 1);

        let evs = human
            .session_events(&HumanSessionEventsRequest {
                session_id: session_id.clone(),
                position: SessionEventsPosition::Around {
                    event_id: event_id.clone(),
                },
                only_human: false,
                limit: Some(10),
            })
            .await
            .unwrap();
        let SessionEventsOutcome::Found(ev_page) = evs else {
            panic!("expected session events found under {mode:?}");
        };
        assert_eq!(ev_page.total, 2);
        assert_eq!(ev_page.human_total, 1);

        let mems = human
            .session_memories(&HumanSessionMemoriesRequest {
                session_id: session_id.clone(),
                limit: Some(10),
                cursor: None,
            })
            .await
            .unwrap();
        let SessionMemoriesOutcome::Found(mem_page) = mems else {
            panic!("expected session memories found under {mode:?}");
        };
        assert_eq!(mem_page.total, 1);
        assert_eq!(mem_page.pending_total, 1);
        assert_eq!(mem_page.items[0].memory.memory_id, mid);
        assert!(mem_page.items[0].pending.is_some());
    }

    // 4. Hard delete the memory -> immediately disappears from `sessions` counts and `session_memories`.
    let target = PurgeTarget::Memory(mid.clone());
    let PurgePlanOutcome::Planned(plan) = human
        .purge_plan(&HumanPurgePlanRequest {
            target: target.clone(),
        })
        .await
        .unwrap()
        .outcome
    else {
        panic!("expected purge plan");
    };
    let purge_resp = human
        .purge(&HumanPurgeRequest {
            target,
            plan_token: plan.plan_token,
        })
        .await
        .unwrap();
    assert!(matches!(purge_resp.outcome, PurgeOutcome::Purged(_)));

    let listed_after_mem_purge = human
        .sessions(&HumanSessionsRequest::default())
        .await
        .unwrap();
    assert_eq!(listed_after_mem_purge.items[0].memory_count, 0);
    assert_eq!(listed_after_mem_purge.items[0].pending_count, 0);
    let SessionMemoriesOutcome::Found(mem_after) = human
        .session_memories(&HumanSessionMemoriesRequest {
            session_id: session_id.clone(),
            limit: None,
            cursor: None,
        })
        .await
        .unwrap()
    else {
        panic!("expected session found");
    };
    assert_eq!(mem_after.total, 0);
    assert_eq!(mem_after.pending_total, 0);

    // 5. Hard delete the session -> immediately gone from all 3 routes.
    let s_target = PurgeTarget::Session(session_id.clone());
    let PurgePlanOutcome::Planned(s_plan) = human
        .purge_plan(&HumanPurgePlanRequest {
            target: s_target.clone(),
        })
        .await
        .unwrap()
        .outcome
    else {
        panic!("expected session purge plan");
    };
    let s_purge = human
        .purge(&HumanPurgeRequest {
            target: s_target,
            plan_token: s_plan.plan_token,
        })
        .await
        .unwrap();
    assert!(matches!(s_purge.outcome, PurgeOutcome::Purged(_)));

    assert_eq!(
        human
            .sessions(&HumanSessionsRequest::default())
            .await
            .unwrap()
            .total,
        0
    );
    assert_eq!(
        human
            .session_events(&HumanSessionEventsRequest {
                session_id: session_id.clone(),
                position: SessionEventsPosition::Start,
                only_human: false,
                limit: None,
            })
            .await
            .unwrap(),
        SessionEventsOutcome::SessionNotFound
    );
    assert_eq!(
        human
            .session_memories(&HumanSessionMemoriesRequest {
                session_id,
                limit: None,
                cursor: None,
            })
            .await
            .unwrap(),
        SessionMemoriesOutcome::SessionNotFound
    );

    let _ = tx.send(());
    server.await.unwrap();
}
