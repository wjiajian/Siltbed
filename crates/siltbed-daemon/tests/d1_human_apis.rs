#![cfg(unix)]
#![allow(clippy::too_many_lines)]

//! Daemon integration tests for Phase 3 D1 human routes (§11.1, §11.4):
//! - `POST /v1/human/memories`, `POST /v1/human/memory_history`, `POST /v1/human/edit`
//! - `POST /v1/human/review` returns `head_provider` and `head_native_session_id`
//! - All three new routes work under `Full`, `WriteOnly`, and `HumanOnly` access tiers
//! - `/v1/agent/{memories,memory_history,edit}` are never exposed (404 in `full`, 403 when disabled)
//! - Unknown fields are rejected with 400 `unknown_field`
//! - Hard delete immediately removes memories from `memories` and `memory_history`

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Arc;

use siltbed_api::agent::AgentClient;
use siltbed_core::api::agent::{AgentContext, AgentRememberRequest};
use siltbed_core::api::human::{
    HumanAccessSetRequest, HumanEditRequest, HumanMemoriesRequest, HumanMemoryHistoryRequest,
    HumanPurgePlanRequest, HumanPurgeRequest, HumanReviewRequest, MemoryHistoryOutcome,
    MemoryListState, MemoryProjectFilter,
};
use siltbed_core::api::memory::{RememberOutcome, SupersedeDecision};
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
async fn d1_routes_work_across_all_three_access_tiers_and_stay_off_agent_router() {
    let (_tmp, paths) = short_temp_paths("sbd1acc");
    let cwd = "/work/d1-project";

    // Seed project + one ingested session event so `anchor` resolves in `memory_history`.
    let event_id = {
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
            locator: "/synthetic/d1.jsonl".into(),
            expected_cursor: None,
            next_cursor: SourceCursor {
                byte_offset: 64,
                item: 0,
            },
            fingerprint: None,
            parser_version: 1,
            author_rule_version: 1,
            file: None,
            reread: false,
            sessions: vec![SessionInput {
                native_session_id: "sess-d1".into(),
                parent_native_session_id: None,
                parent_from_t3: false,
                project_id: Some(proj.project_id),
                title: Some("D1 session".into()),
                cwd: Some(cwd.into()),
                vendor_meta: None,
                started_at: Some(1_000),
                last_event_at: Some(1_500),
            }],
            events: vec![NormalizedEvent {
                provider: "claude_code".into(),
                native_session_id: "sess-d1".into(),
                native_event_id: Some("ev-d1-1".into()),
                dedupe_key: "dk-d1-1".into(),
                ordinal: 0,
                role: TranscriptRole::User,
                author_kind: AuthorKind::Human,
                origin_kind: OriginKind::Direct,
                author_basis: "user_message".into(),
                text: "Remember to prefer small focused commits.".into(),
                actions: Vec::new(),
                quoted_spans: Vec::new(),
                t3_quoted_spans: Vec::new(),
                vendor_meta: serde_json::Value::Null,
                occurred_at: Some(1_500),
                parser_version: 1,
                author_rule_version: 1,
            }],
            issues: Vec::new(),
        };
        match truth.ingest_batch(&batch, 1_500).unwrap() {
            siltbed_store::IngestOutcome::Applied(rep) => rep.affected_event_ids[0].clone(),
            other => panic!("unexpected ingest outcome: {other:?}"),
        }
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

    // Create one proposed memory via agent so review carries provider & native_session_id.
    let RememberOutcome::Written { state, .. } = agent
        .remember(&AgentRememberRequest {
            context: AgentContext {
                provider: "claude_code".into(),
                native_session_id: Some("sess-d1".into()),
                t3_thread_id: None,
                cwd: Some(cwd.into()),
                git_remote: None,
                git_common_dir: None,
                git_branch: Some("main".into()),
            },
            scope: Scope::Project,
            project: BootstrapProjectSelector::Current,
            lifecycle: Lifecycle::Durable,
            topic_key: Some("git/commits".into()),
            memory_id: None,
            expected_version: None,
            supersedes_memory_id: None,
            category: Category::Workflow,
            stance: Stance::Affirmed,
            title: "Small commits".into(),
            body: "Prefer small focused commits.".into(),
            reason: "user workflow".into(),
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
    let mut head_vid = state.version_id;

    // `review` returns `head_provider` and `head_native_session_id`.
    let rev = human.review(&HumanReviewRequest::default()).await.unwrap();
    assert_eq!(rev.items.len(), 1);
    assert_eq!(rev.items[0].head_provider.as_deref(), Some("claude_code"));
    assert_eq!(
        rev.items[0].head_native_session_id.as_deref(),
        Some("sess-d1")
    );

    // Reject unknown fields on all 3 new routes.
    for (route, payload) in [
        (routes::HUMAN_MEMORIES, r#"{"state":"effective","bogus":1}"#),
        (
            routes::HUMAN_MEMORY_HISTORY,
            r#"{"memory_id":"m-1","bogus":1}"#,
        ),
        (
            routes::HUMAN_EDIT,
            r#"{"memory_id":"m-1","expected_version":"v-1","category":"fact","stance":"affirmed","title":"t","body":"b","reason":"r","bogus":1}"#,
        ),
    ] {
        let (status, body) = raw_uds_post(sock.clone(), route.into(), payload.into()).await;
        assert_eq!(
            status, 400,
            "route {route} must reject unknown field: {body}"
        );
        assert!(body.contains(routes::error_codes::UNKNOWN_FIELD));
    }

    // Verify all 3 new human routes succeed in Full, WriteOnly, and HumanOnly modes,
    // while `/v1/agent/{memories,memory_history,edit}` never exist.
    for (idx, mode) in [
        AgentAccessMode::Full,
        AgentAccessMode::WriteOnly,
        AgentAccessMode::HumanOnly,
    ]
    .into_iter()
    .enumerate()
    {
        human
            .access_set(&HumanAccessSetRequest {
                agent_mode: Some(mode),
                require_terminal: None,
            })
            .await
            .unwrap();

        // Agent-prefixed paths must never exist.
        for path in [
            "/v1/agent/memories",
            "/v1/agent/memory_history",
            "/v1/agent/edit",
        ] {
            let (status, _) = raw_uds_post(sock.clone(), path.into(), "{}".into()).await;
            let expected = if mode == AgentAccessMode::Full {
                404
            } else {
                403
            };
            assert_eq!(
                status, expected,
                "unexpected status for {path} under {mode:?}"
            );
        }

        // `memories` works under this mode.
        let list_state = if idx == 0 {
            MemoryListState::Proposed
        } else {
            MemoryListState::Effective
        };
        let listed = human
            .memories(&HumanMemoriesRequest {
                state: list_state,
                project: MemoryProjectFilter::All,
                limit: Some(50),
                cursor: None,
            })
            .await
            .unwrap();
        assert!(listed.items.iter().any(|i| i.memory_id == mid));

        // `memory_history` works under this mode.
        let hist = human
            .memory_history(&HumanMemoryHistoryRequest {
                memory_id: mid.clone(),
                version_id: None,
            })
            .await
            .unwrap();
        let MemoryHistoryOutcome::Found(h) = hist else {
            panic!("expected memory history found under {mode:?}");
        };
        if idx == 0 {
            assert_eq!(
                h.anchor.as_ref().map(|a| &a.event_id),
                Some(&event_id),
                "head version anchor should point to ingested event"
            );
        }

        // `edit` works under this mode.
        let edited = human
            .edit(&HumanEditRequest {
                memory_id: mid.clone(),
                expected_version: head_vid.clone(),
                category: Category::Workflow,
                stance: Stance::Affirmed,
                title: format!("Small commits v{}", idx + 2),
                body: format!("Prefer small focused commits (rev {}).", idx + 2),
                reason: format!("edit under {mode:?}"),
                supersede_decision: None,
                expected_state: None,
            })
            .await
            .unwrap();
        match edited {
            RememberOutcome::Written { state, .. } => {
                head_vid = state.version_id;
            }
            other => panic!("expected Written under {mode:?}, got {other:?}"),
        }
    }

    // Hard delete immediately removes memory from both `memories` and `memory_history`.
    let target = PurgeTarget::Memory(mid.clone());
    let plan_resp = human
        .purge_plan(&HumanPurgePlanRequest {
            target: target.clone(),
        })
        .await
        .unwrap();
    let PurgePlanOutcome::Planned(plan) = plan_resp.outcome else {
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

    let after_mem = human
        .memories(&HumanMemoriesRequest {
            state: MemoryListState::Effective,
            project: MemoryProjectFilter::All,
            limit: Some(50),
            cursor: None,
        })
        .await
        .unwrap();
    assert_eq!(after_mem.items.len(), 0);
    assert_eq!(
        human
            .memory_history(&HumanMemoryHistoryRequest {
                memory_id: mid,
                version_id: None,
            })
            .await
            .unwrap(),
        MemoryHistoryOutcome::NotFound
    );

    // Confirm SupersedeDecision wire roundtrip compiles & works on `edit` (unused import guard).
    let _ = SupersedeDecision::Decline;

    let _ = tx.send(());
    server.await.unwrap();
}
