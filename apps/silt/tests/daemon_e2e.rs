#![cfg(unix)]
#![allow(clippy::too_many_lines)]

mod common;

use std::fs;
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::time::{Duration, Instant};

use common::{
    TestEnv, assert_no_bytes_under, raw_uds_http, sample_context, sample_remember_req,
    wait_daemon_ready, wait_index_ready,
};
use siltbed_api::agent::AgentClient;
use siltbed_api::{ApiError, DAEMON_LOG_FILENAME, routes};
use siltbed_core::api::agent::{AgentBootstrapRequest, AgentOpenRequest, AgentRecallRequest};
use siltbed_core::api::backup::BackupOutcome;
use siltbed_core::api::human::{
    HumanApproveRequest, HumanBackupRequest, HumanBootstrapRequest, HumanDismissRequest,
    HumanOpenRequest, HumanPinRequest, HumanPurgePlanRequest, HumanPurgeRequest,
    HumanReviewRequest,
};
use siltbed_core::api::limits::MAX_REQUEST_BODY_BYTES;
use siltbed_core::api::memory::{ApproveOutcome, PinOutcome, RememberOutcome};
use siltbed_core::api::purge::{PurgeOutcome, PurgePlanOutcome, PurgeTarget};
use siltbed_core::api::rpc::{
    BootstrapProjectSelector, ErrorEnvelope, OpenOutcome, OpenTarget, ReadProjectSelector,
};
use siltbed_core::api::search::{RecallHitItem, RecallOutcome, RecallRequest};
use siltbed_core::ids::EventId;
use siltbed_core::ingest::{NormalizedEvent, SourceCursor};
use siltbed_core::model::{AuthorKind, HeadState, OriginKind, TranscriptRole};
use siltbed_core::recall::{RecallLayer, RecallProjectFilter};
use siltbed_human_api::HumanClient;
use siltbed_store::{
    EnsureProjectOutcome, IngestBatch, IngestOutcome, ProjectIdentity, SessionInput, TruthStore,
};

#[tokio::test]
async fn full_lifecycle_remember_approve_read_and_purge_leaves_zero_bytes() {
    let env = TestEnv::new("sbd1");
    let project_dir = env.home.join("repo-alpha");
    let project_cwd = project_dir.to_str().unwrap().to_string();

    let event_canary = "SILTBED_EVENT_CANARY_9821";
    let mem_title = "SILTBED_MEM_TITLE_4412";
    let mem_body = "SILTBED_MEM_BODY_7731";

    // Seed an L1 transcript event via store API before launching the daemon so we test
    // hard-deleting both L2 memories and L1 transcript text end-to-end.
    let seeded_event_id: EventId = {
        let mut store = TruthStore::open_or_init(&env.paths).unwrap();
        let EnsureProjectOutcome::Resolved(proj) = store
            .ensure_project(
                &ProjectIdentity {
                    cwd: Some(project_cwd.clone()),
                    ..ProjectIdentity::default()
                },
                1_000,
            )
            .unwrap()
        else {
            panic!("expected resolved project");
        };
        let batch = IngestBatch {
            provider: "claude_code".to_string(),
            locator: "/synthetic/seed-session.jsonl".to_string(),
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
                native_session_id: "sess-seed-1".to_string(),
                parent_native_session_id: None,
                parent_from_t3: false,
                project_id: Some(proj.project_id),
                title: Some("seed session".to_string()),
                cwd: Some(project_cwd.clone()),
                vendor_meta: None,
                started_at: Some(1_000),
                last_event_at: Some(1_000),
            }],
            events: vec![NormalizedEvent {
                provider: "claude_code".to_string(),
                native_session_id: "sess-seed-1".to_string(),
                native_event_id: Some("ev-seed-1".to_string()),
                dedupe_key: "dk-seed-1".to_string(),
                ordinal: 0,
                role: TranscriptRole::User,
                author_kind: AuthorKind::Human,
                origin_kind: OriginKind::Direct,
                author_basis: "user_message".to_string(),
                text: format!("Remember this synthetic phrase {event_canary} forever."),
                actions: Vec::new(),
                quoted_spans: Vec::new(),
                t3_quoted_spans: Vec::new(),
                vendor_meta: serde_json::Value::Null,
                occurred_at: Some(1_000),
                parser_version: 1,
                author_rule_version: 1,
            }],
            issues: Vec::new(),
        };
        let IngestOutcome::Applied(report) = store.ingest_batch(&batch, 1_000).unwrap() else {
            panic!("expected applied ingest");
        };
        report.affected_event_ids[0].clone()
    };

    let mut daemon = env.spawn_daemon(false, None);
    let agent = env.agent();
    let human = env.human();
    wait_daemon_ready(&human).await;
    wait_index_ready(&human).await;

    // 1. Agent remembers a memory -> starts as proposed.
    let RememberOutcome::Written {
        state: mem_state, ..
    } = agent
        .remember(&sample_remember_req(
            &project_cwd,
            mem_title,
            mem_body,
            Some("alpha/convention"),
        ))
        .await
        .unwrap()
    else {
        panic!("expected Written");
    };
    assert_eq!(mem_state.head_state, HeadState::Proposed);
    assert!(!mem_state.is_effective);

    // 2. Human reviews & approves it.
    let review = human.review(&HumanReviewRequest::default()).await.unwrap();
    assert_eq!(review.total, 1);
    let item = &review.items[0];
    assert_eq!(item.memory_id, mem_state.memory_id);
    assert_eq!(item.head_version_id, mem_state.version_id);

    let approve = human
        .approve(&HumanApproveRequest {
            memory_id: item.memory_id.clone(),
            version_id: item.head_version_id.clone(),
            content_hash: item.head_content_hash,
            supersede_decision: None,
            reason: Some("looks good".to_string()),
            expected_state: None,
        })
        .await
        .unwrap();
    assert!(matches!(approve, ApproveOutcome::Approved { .. }));

    // 3. `bootstrap`, `recall`, and `open` all see the approved memory (and event).
    let boot = agent
        .bootstrap(&AgentBootstrapRequest {
            context: sample_context(&project_cwd),
            project: BootstrapProjectSelector::Current,
            token_budget: None,
        })
        .await
        .unwrap();
    assert!(boot.text.contains(mem_title));
    assert!(boot.text.contains(mem_body));
    assert!(boot.project_id.is_some());

    let RecallOutcome::Ok(mem_recall) = agent
        .recall(&AgentRecallRequest {
            context: sample_context(&project_cwd),
            queries: vec![mem_body.to_string()],
            layer: RecallLayer::All,
            project: ReadProjectSelector::Current,
            after: None,
            before: None,
            as_of: None,
            include_current_session: true,
            limit: 10,
            cursor: None,
            caller: None,
        })
        .await
        .unwrap()
    else {
        panic!("expected RecallOutcome::Ok for memory");
    };
    assert!(mem_recall.hits.iter().any(|h| matches!(
        &h.item,
        RecallHitItem::Memory(m) if m.memory_id == mem_state.memory_id
    )));

    let RecallOutcome::Ok(ev_recall) = agent
        .recall(&AgentRecallRequest {
            context: sample_context(&project_cwd),
            queries: vec![event_canary.to_string()],
            layer: RecallLayer::Transcripts,
            project: ReadProjectSelector::Current,
            after: None,
            before: None,
            as_of: None,
            include_current_session: true,
            limit: 10,
            cursor: None,
            caller: None,
        })
        .await
        .unwrap()
    else {
        panic!("expected RecallOutcome::Ok for event");
    };
    assert!(ev_recall.hits.iter().any(|h| matches!(
        &h.item,
        RecallHitItem::Event(e) if e.event_id == seeded_event_id
    )));

    let open_mem = agent
        .open(&AgentOpenRequest {
            context: sample_context(&project_cwd),
            target: OpenTarget::Memory {
                memory_id: mem_state.memory_id.clone(),
                version_id: None,
            },
        })
        .await
        .unwrap();
    assert!(matches!(
        open_mem,
        OpenOutcome::Memory(ref d) if d.version.body == mem_body
    ));

    let open_ev = agent
        .open(&AgentOpenRequest {
            context: sample_context(&project_cwd),
            target: OpenTarget::Events {
                event_id: seeded_event_id.clone(),
                session_id: None,
                before: 0,
                after: 0,
                text_from: 0,
            },
        })
        .await
        .unwrap();
    assert!(matches!(open_ev, OpenOutcome::Events(_)));

    // 4. Hard-delete the memory via `purge_plan` + `purge`.
    let mem_target = PurgeTarget::Memory(mem_state.memory_id.clone());
    let plan_resp = human
        .purge_plan(&HumanPurgePlanRequest {
            target: mem_target.clone(),
        })
        .await
        .unwrap();
    let PurgePlanOutcome::Planned(mem_plan) = plan_resp.outcome else {
        panic!("expected Planned for memory");
    };
    assert_eq!(mem_plan.memories_to_delete, 1);

    let purge_resp = human
        .purge(&HumanPurgeRequest {
            target: mem_target,
            plan_token: mem_plan.plan_token,
        })
        .await
        .unwrap();
    assert!(matches!(purge_resp.outcome, PurgeOutcome::Purged(_)));
    assert!(
        purge_resp.cleanup.as_ref().is_some_and(|c| c.complete),
        "memory purge cleanup must complete: {:?}",
        purge_resp.cleanup
    );

    // 5. Hard-delete the seeded L1 transcript event via `purge_plan` + `purge`.
    let ev_target = PurgeTarget::Event(seeded_event_id.clone());
    let ev_plan_resp = human
        .purge_plan(&HumanPurgePlanRequest {
            target: ev_target.clone(),
        })
        .await
        .unwrap();
    let PurgePlanOutcome::Planned(ev_plan) = ev_plan_resp.outcome else {
        panic!("expected Planned for event");
    };
    assert_eq!(ev_plan.events_to_delete, 1);

    let ev_purge_resp = human
        .purge(&HumanPurgeRequest {
            target: ev_target,
            plan_token: ev_plan.plan_token,
        })
        .await
        .unwrap();
    assert!(matches!(ev_purge_resp.outcome, PurgeOutcome::Purged(_)));
    assert!(
        ev_purge_resp.cleanup.as_ref().is_some_and(|c| c.complete),
        "event purge cleanup must complete: {:?}",
        ev_purge_resp.cleanup
    );

    // 6. None of `bootstrap`, `recall`, `open` see the purged memory or event.
    let boot_after = human
        .bootstrap(&HumanBootstrapRequest {
            project_id: boot.project_id,
            token_budget: None,
        })
        .await
        .unwrap();
    assert_eq!(boot_after.text, "");

    let RecallOutcome::Ok(recall_after) = human
        .recall(&RecallRequest {
            queries: vec![mem_body.to_string(), event_canary.to_string()],
            layer: RecallLayer::All,
            projects: RecallProjectFilter::All,
            include_human_only_states: true,
            ..RecallRequest::default()
        })
        .await
        .unwrap()
    else {
        panic!("expected RecallOutcome::Ok after purge");
    };
    assert_eq!(recall_after.hits, Vec::new());

    assert_eq!(
        human
            .open(&HumanOpenRequest {
                target: OpenTarget::Memory {
                    memory_id: mem_state.memory_id,
                    version_id: None,
                },
                include_human_only_states: true,
            })
            .await
            .unwrap(),
        OpenOutcome::MemoryNotFound
    );

    let shutdown = human.shutdown().await.unwrap();
    assert!(shutdown.accepted);
    let exit = daemon.wait_exit(Duration::from_secs(5));
    assert!(exit.success());

    // 7. Byte-level scan across EVERY file under `<root>`: zero residue.
    assert_no_bytes_under(env.paths.root(), &[mem_title, mem_body, event_canary]);
}

#[tokio::test]
async fn purge_plan_token_is_rejected_with_zero_writes_when_target_changes() {
    let env = TestEnv::new("sbd2");
    let cwd = env.home.join("repo-token").to_str().unwrap().to_string();
    let mut daemon = env.spawn_daemon(false, None);
    let agent = env.agent();
    let human = env.human();
    wait_daemon_ready(&human).await;
    wait_index_ready(&human).await;

    let RememberOutcome::Written { state: mem, .. } = agent
        .remember(&sample_remember_req(
            &cwd,
            "Token test title",
            "Token test body content",
            Some("token/test"),
        ))
        .await
        .unwrap()
    else {
        panic!("expected Written");
    };

    let review = human.review(&HumanReviewRequest::default()).await.unwrap();
    let item = &review.items[0];
    assert!(matches!(
        human
            .approve(&HumanApproveRequest {
                memory_id: mem.memory_id.clone(),
                version_id: mem.version_id.clone(),
                content_hash: item.head_content_hash,
                supersede_decision: None,
                reason: None,
                expected_state: None,
            })
            .await
            .unwrap(),
        ApproveOutcome::Approved { .. }
    ));

    // Take preview before mutating.
    let target = PurgeTarget::Memory(mem.memory_id.clone());
    let PurgePlanOutcome::Planned(plan_before) = human
        .purge_plan(&HumanPurgePlanRequest {
            target: target.clone(),
        })
        .await
        .unwrap()
        .outcome
    else {
        panic!("expected Planned");
    };
    assert!(!plan_before.deleted_memories[0].pinned);

    // Mutate the memory (pin it) so the purge plan changes.
    assert!(matches!(
        human
            .pin(&HumanPinRequest {
                memory_id: mem.memory_id.clone(),
                reason: Some("lock it".to_string()),
                expected_state: None,
            })
            .await
            .unwrap(),
        PinOutcome::Pinned { .. }
    ));

    let status_before = human.status().await.unwrap();

    // Execute purge with stale token -> PlanChanged, zero writes.
    let resp = human
        .purge(&HumanPurgeRequest {
            target,
            plan_token: plan_before.plan_token.clone(),
        })
        .await
        .unwrap();
    let PurgeOutcome::PlanChanged(new_plan) = resp.outcome else {
        panic!("expected PlanChanged, got {:?}", resp.outcome);
    };
    assert_ne!(new_plan.plan_token, plan_before.plan_token);
    assert!(new_plan.deleted_memories[0].pinned);
    assert!(resp.cleanup.is_none());

    let status_after = human.status().await.unwrap();
    assert_eq!(
        status_after.store.latest_seq,
        status_before.store.latest_seq
    );
    assert_eq!(
        status_after.store.active_memories,
        status_before.store.active_memories
    );
    assert!(!status_after.store.purge_cleanup_pending);

    let still_there = human
        .open(&HumanOpenRequest {
            target: OpenTarget::Memory {
                memory_id: mem.memory_id,
                version_id: None,
            },
            include_human_only_states: true,
        })
        .await
        .unwrap();
    assert!(matches!(still_there, OpenOutcome::Memory(_)));

    daemon.stop();
}

#[tokio::test]
async fn rejects_origin_bad_host_oversized_body_bad_json_and_unknown_actor_without_leaking_input() {
    let env = TestEnv::new("sbd3");
    let mut daemon = env.spawn_daemon(false, None);
    let human = env.human();
    wait_daemon_ready(&human).await;

    let sock = env.paths.validated_daemon_socket().unwrap();
    let canary = "SECRET_CANARY_LEAK_CHECK_8842";

    // 1. Origin header present -> 403 forbidden_origin.
    let req_origin = format!(
        "GET {} HTTP/1.1\r\nHost: localhost\r\nOrigin: https://{canary}.example\r\nConnection: close\r\n\r\n",
        routes::HELLO
    );
    let (status, body) = raw_uds_http(sock.clone(), req_origin).await;
    assert_eq!(status, 403);
    let env_err: ErrorEnvelope = serde_json::from_str(&body).unwrap();
    assert_eq!(env_err.error.code, routes::error_codes::FORBIDDEN_ORIGIN);
    assert!(!body.contains(canary));

    // 2. Wrong Host header -> 403 invalid_host.
    let req_host = format!(
        "GET {} HTTP/1.1\r\nHost: {canary}.evil\r\nConnection: close\r\n\r\n",
        routes::HELLO
    );
    let (status, body) = raw_uds_http(sock.clone(), req_host).await;
    assert_eq!(status, 403);
    let env_err: ErrorEnvelope = serde_json::from_str(&body).unwrap();
    assert_eq!(env_err.error.code, routes::error_codes::INVALID_HOST);
    assert!(!body.contains(canary));

    // 3. Body exceeding 512 KiB -> 413 payload_too_large.
    let huge_pad = "a".repeat(MAX_REQUEST_BODY_BYTES + 128);
    let huge_body = format!("{{\"title\":\"{canary}{huge_pad}\"}}");
    let req_huge = format!(
        "POST {} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        routes::AGENT_REMEMBER,
        huge_body.len(),
        huge_body
    );
    let (status, body) = raw_uds_http(sock.clone(), req_huge).await;
    assert_eq!(status, 413);
    let env_err: ErrorEnvelope = serde_json::from_str(&body).unwrap();
    assert_eq!(env_err.error.code, routes::error_codes::PAYLOAD_TOO_LARGE);
    assert!(!body.contains(canary));

    // 4. Malformed JSON -> 400 invalid_json (line/col only, no input echoed).
    let bad_json = format!("{{\"title\":\"{canary}\", broken");
    let req_bad_json = format!(
        "POST {} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        routes::AGENT_REMEMBER,
        bad_json.len(),
        bad_json
    );
    let (status, body) = raw_uds_http(sock.clone(), req_bad_json).await;
    assert_eq!(status, 400);
    let env_err: ErrorEnvelope = serde_json::from_str(&body).unwrap();
    assert_eq!(env_err.error.code, routes::error_codes::INVALID_JSON);
    assert!(env_err.error.message.contains("line 1"));
    assert!(!body.contains(canary));
    assert!(!body.contains("broken"));

    // 5. Unknown privileged field `actor` on Agent route -> 400 unknown_field, no leak.
    let extra_actor = format!(
        "{{\"actor\":\"human\",\"{canary}\":true,\"context\":{{\"provider\":\"claude_code\"}},\"scope\":\"global\",\"category\":\"fact\",\"title\":\"t\",\"body\":\"b\",\"reason\":\"r\"}}"
    );
    let req_actor = format!(
        "POST {} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        routes::AGENT_REMEMBER,
        extra_actor.len(),
        extra_actor
    );
    let (status, body) = raw_uds_http(sock, req_actor).await;
    assert_eq!(status, 400);
    let env_err: ErrorEnvelope = serde_json::from_str(&body).unwrap();
    assert_eq!(env_err.error.code, routes::error_codes::UNKNOWN_FIELD);
    assert!(!body.contains("actor"));
    assert!(!body.contains(canary));

    daemon.stop();
}

#[tokio::test]
async fn index_not_ready_affects_only_recall_and_reader_pool_reopens_after_rebuild() {
    let env = TestEnv::new("sbd4");
    let cwd = env.home.join("repo-idx").to_str().unwrap().to_string();

    // Initialize `store.db` first so `TruthStore::open_or_init` does not treat an unexpected
    // `index.db` directory as a prior usage trace with a missing truth store (§3.11), then place
    // a directory at `<root>/index.db` so `IndexStore::open` fails at daemon startup.
    {
        let _store = TruthStore::open_or_init(&env.paths).unwrap();
    }
    fs::create_dir_all(env.paths.index_db()).unwrap();

    let mut daemon = env.spawn_daemon(false, None);
    let agent = env.agent();
    let human = env.human();
    wait_daemon_ready(&human).await;

    // Give the indexer thread a brief moment to fail its initial open.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let st = human.status().await.unwrap();
    assert!(!st.index_ready);
    assert_eq!(st.index_applied_seq, None);

    // Non-recall routes all succeed while index is unavailable.
    let RememberOutcome::Written { state: m1, .. } = agent
        .remember(&sample_remember_req(
            &cwd,
            "Index Recovery Memory One",
            "UNIQUE_FIRST_INDEX_WORD_1101",
            Some("idx/one"),
        ))
        .await
        .unwrap()
    else {
        panic!("expected Written");
    };
    let review = human.review(&HumanReviewRequest::default()).await.unwrap();
    assert!(matches!(
        human
            .approve(&HumanApproveRequest {
                memory_id: m1.memory_id.clone(),
                version_id: m1.version_id.clone(),
                content_hash: review.items[0].head_content_hash,
                supersede_decision: None,
                reason: None,
                expected_state: None,
            })
            .await
            .unwrap(),
        ApproveOutcome::Approved { .. }
    ));
    let boot = agent
        .bootstrap(&AgentBootstrapRequest {
            context: sample_context(&cwd),
            project: BootstrapProjectSelector::Current,
            token_budget: None,
        })
        .await
        .unwrap();
    assert!(boot.text.contains("UNIQUE_FIRST_INDEX_WORD_1101"));
    assert!(matches!(
        agent
            .open(&AgentOpenRequest {
                context: sample_context(&cwd),
                target: OpenTarget::Memory {
                    memory_id: m1.memory_id.clone(),
                    version_id: None,
                },
            })
            .await
            .unwrap(),
        OpenOutcome::Memory(_)
    ));

    // Recall MUST return 503 index_not_ready for both agent and human.
    let err_agent = agent
        .recall(&AgentRecallRequest {
            context: sample_context(&cwd),
            queries: vec!["UNIQUE_FIRST_INDEX_WORD_1101".to_string()],
            layer: RecallLayer::All,
            project: ReadProjectSelector::All,
            after: None,
            before: None,
            as_of: None,
            include_current_session: true,
            limit: 10,
            cursor: None,
            caller: None,
        })
        .await
        .unwrap_err();
    assert!(
        matches!(
            err_agent,
            ApiError::Remote { status, ref code, .. }
                if status.as_u16() == 503 && code == routes::error_codes::INDEX_NOT_READY
        ),
        "expected 503 index_not_ready, got {err_agent:?}"
    );

    let err_human = human
        .recall(&RecallRequest {
            queries: vec!["UNIQUE_FIRST_INDEX_WORD_1101".to_string()],
            ..RecallRequest::default()
        })
        .await
        .unwrap_err();
    assert!(
        matches!(
            err_human,
            ApiError::Remote { status, ref code, .. }
                if status.as_u16() == 503 && code == routes::error_codes::INDEX_NOT_READY
        ),
        "expected 503 index_not_ready, got {err_human:?}"
    );

    // Unblock `index.db` and trigger a write so the indexer creates and catches up the index.
    fs::remove_dir(env.paths.index_db()).unwrap();
    let _ = human
        .pin(&HumanPinRequest {
            memory_id: m1.memory_id.clone(),
            reason: None,
            expected_state: None,
        })
        .await
        .unwrap();
    wait_index_ready(&human).await;

    // Warm the reader pool with read-only connections pointing at the original `index.db` inode.
    let inode_before = fs::metadata(env.paths.index_db()).unwrap().ino();
    let RecallOutcome::Ok(hit1) = human
        .recall(&RecallRequest {
            queries: vec!["UNIQUE_FIRST_INDEX_WORD_1101".to_string()],
            ..RecallRequest::default()
        })
        .await
        .unwrap()
    else {
        panic!("expected Ok recall after index ready");
    };
    assert_eq!(hit1.hits.len(), 1);

    // Replace `index.db` on disk with an unusable file to force recreation + rebuild on next change.
    fs::remove_file(env.paths.index_db()).unwrap();
    fs::write(env.paths.index_db(), b"not a sqlite index").unwrap();

    let RememberOutcome::Written { state: m2, .. } = agent
        .remember(&sample_remember_req(
            &cwd,
            "Index Recovery Memory Two",
            "UNIQUE_REBUILT_INDEX_WORD_2202",
            Some("idx/two"),
        ))
        .await
        .unwrap()
    else {
        panic!("expected Written m2");
    };

    // Wait for the indexer to recreate/rebuild `index.db` and catch up through `m2`.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let st = human.status().await.unwrap();
        if st.index_ready && st.index_lag == Some(0) {
            break;
        }
        assert!(Instant::now() < deadline, "index did not rebuild in time");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let inode_after = fs::metadata(env.paths.index_db()).unwrap().ino();
    assert_ne!(
        inode_after, inode_before,
        "rebuilt index.db must be a new file inode"
    );

    // Cached read-only connections in the reader pool MUST switch to the new index file and
    // see both the old memory and the newly indexed memory.
    let RecallOutcome::Ok(hit2) = human
        .recall(&RecallRequest {
            queries: vec!["UNIQUE_REBUILT_INDEX_WORD_2202".to_string()],
            ..RecallRequest::default()
        })
        .await
        .unwrap()
    else {
        panic!("expected Ok recall after rebuild");
    };
    assert!(hit2.hits.iter().any(|h| matches!(
        &h.item,
        RecallHitItem::Memory(m) if m.memory_id == m2.memory_id
    )));

    daemon.stop();
}

#[tokio::test]
async fn halted_writer_rejects_writes_with_store_corrupt_while_reads_and_status_keep_working() {
    let env = TestEnv::new("sbd5");
    let cwd = env.home.join("repo-corrupt").to_str().unwrap().to_string();

    // Phase 1: create one clean memory and one canary memory whose indexed `topic_key`
    // we will desynchronize between table and index in `store.db`.
    let mut daemon1 = env.spawn_daemon(false, None);
    let agent = env.agent();
    let human = env.human();
    wait_daemon_ready(&human).await;
    wait_index_ready(&human).await;

    let RememberOutcome::Written { state: good, .. } = agent
        .remember(&sample_remember_req(
            &cwd,
            "Readable After Halt",
            "HALTD_READABLE_BODY_5512",
            Some("clean/memory"),
        ))
        .await
        .unwrap()
    else {
        panic!("expected Written");
    };
    let rev = human.review(&HumanReviewRequest::default()).await.unwrap();
    assert!(matches!(
        human
            .approve(&HumanApproveRequest {
                memory_id: good.memory_id.clone(),
                version_id: good.version_id.clone(),
                content_hash: rev.items[0].head_content_hash,
                supersede_decision: None,
                reason: None,
                expected_state: None,
            })
            .await
            .unwrap(),
        ApproveOutcome::Approved { .. }
    ));

    let canary_topic = "corrupt-index-topic-aaaa1234";
    let _ = agent
        .remember(&sample_remember_req(
            &cwd,
            "Canary For Index Desync",
            "dummy body",
            Some(canary_topic),
        ))
        .await
        .unwrap();

    // Cleanly stop daemon, then run a sole-connection `startup_maintenance` so WAL is truncated
    // into `store.db`, placing both table and index B-tree entries for `canary_topic` in `store.db`.
    let _ = human.shutdown().await.unwrap();
    assert!(daemon1.wait_exit(Duration::from_secs(5)).success());
    {
        let store = TruthStore::open_or_init(&env.paths).unwrap();
        let report = store.startup_maintenance(&env.paths, 10_000).unwrap();
        assert!(report.wal_truncated);
    }
    let mut bytes = fs::read(env.paths.store_db()).unwrap();
    let needle = canary_topic.as_bytes();
    let positions: Vec<usize> = bytes
        .windows(needle.len())
        .enumerate()
        .filter_map(|(idx, win)| (win == needle).then_some(idx))
        .collect();
    assert!(
        positions.len() >= 2,
        "expected topic_key in both table and index B-trees, found {} occurrences",
        positions.len()
    );
    // Mutate only the FIRST occurrence so table and index disagree while B-tree pages remain
    // readable for all other queries.
    let pos = positions[0];
    bytes[pos + needle.len() - 1] = b'9';
    fs::write(env.paths.store_db(), &bytes).unwrap();

    // Phase 2: start daemon again and trigger backup -> `create_backup` detects `SourceCorrupt`
    // and calls `writer.halt("source_corrupt")`.
    let mut daemon2 = env.spawn_daemon(false, None);
    wait_daemon_ready(&human).await;
    wait_index_ready(&human).await;

    let backup_resp = human.backup(&HumanBackupRequest::default()).await.unwrap();
    assert_eq!(backup_resp.outcome, BackupOutcome::SourceCorrupt);

    // Every write now fails with 503 store_corrupt.
    let write_err = agent
        .remember(&sample_remember_req(
            &cwd,
            "Blocked Write",
            "must fail",
            Some("blocked/write"),
        ))
        .await
        .unwrap_err();
    assert!(
        matches!(
            write_err,
            ApiError::Remote { status, ref code, .. }
                if status.as_u16() == 503 && code == routes::error_codes::STORE_CORRUPT
        ),
        "expected 503 store_corrupt on remember, got {write_err:?}"
    );

    let pin_err = human
        .pin(&HumanPinRequest {
            memory_id: good.memory_id.clone(),
            reason: None,
            expected_state: None,
        })
        .await
        .unwrap_err();
    assert!(
        matches!(
            pin_err,
            ApiError::Remote { status, ref code, .. }
                if status.as_u16() == 503 && code == routes::error_codes::STORE_CORRUPT
        ),
        "expected 503 store_corrupt on pin, got {pin_err:?}"
    );

    // Status and read routes continue to work normally.
    let status = human.status().await.unwrap();
    assert_eq!(
        status.writes_halted_reason.as_deref(),
        Some("source_corrupt")
    );
    assert!(status.index_ready);

    let opened = agent
        .open(&AgentOpenRequest {
            context: sample_context(&cwd),
            target: OpenTarget::Memory {
                memory_id: good.memory_id.clone(),
                version_id: None,
            },
        })
        .await
        .unwrap();
    assert!(matches!(
        opened,
        OpenOutcome::Memory(ref d) if d.version.body == "HALTD_READABLE_BODY_5512"
    ));

    let RecallOutcome::Ok(recalled) = agent
        .recall(&AgentRecallRequest {
            context: sample_context(&cwd),
            queries: vec!["HALTD_READABLE_BODY_5512".to_string()],
            layer: RecallLayer::All,
            project: ReadProjectSelector::All,
            after: None,
            before: None,
            as_of: None,
            include_current_session: true,
            limit: 10,
            cursor: None,
            caller: None,
        })
        .await
        .unwrap()
    else {
        panic!("expected Ok recall while writes halted");
    };
    assert!(recalled.hits.iter().any(|h| matches!(
        &h.item,
        RecallHitItem::Memory(m) if m.memory_id == good.memory_id
    )));

    daemon2.stop();
}

#[tokio::test]
async fn concurrent_backup_and_purge_leave_no_deleted_bytes_in_any_backup() {
    let env = TestEnv::new("sbd6");
    let cwd = env.home.join("repo-race").to_str().unwrap().to_string();
    let canary = "CONCURRENT_BACKUP_PURGE_CANARY_6193";

    let mut daemon = env.spawn_daemon(false, None);
    let agent = env.agent();
    let human = env.human();
    wait_daemon_ready(&human).await;
    wait_index_ready(&human).await;

    let RememberOutcome::Written { state: mem, .. } = agent
        .remember(&sample_remember_req(
            &cwd,
            "Concurrent Backup Purge Title",
            canary,
            Some("race/canary"),
        ))
        .await
        .unwrap()
    else {
        panic!("expected Written");
    };
    let rev = human.review(&HumanReviewRequest::default()).await.unwrap();
    assert!(matches!(
        human
            .approve(&HumanApproveRequest {
                memory_id: mem.memory_id.clone(),
                version_id: mem.version_id.clone(),
                content_hash: rev.items[0].head_content_hash,
                supersede_decision: None,
                reason: None,
                expected_state: None,
            })
            .await
            .unwrap(),
        ApproveOutcome::Approved { .. }
    ));

    // Create an initial backup that DOES contain the canary before purging.
    let pre_backup = human.backup(&HumanBackupRequest::default()).await.unwrap();
    assert!(matches!(pre_backup.outcome, BackupOutcome::Created(_)));

    let target = PurgeTarget::Memory(mem.memory_id.clone());
    let PurgePlanOutcome::Planned(plan) = human
        .purge_plan(&HumanPurgePlanRequest {
            target: target.clone(),
        })
        .await
        .unwrap()
        .outcome
    else {
        panic!("expected Planned");
    };

    // Fire backup and purge concurrently; maintenance_lock serializes them in either order so
    // no backup written before or during purge can survive with the purged canary bytes.
    let h1 = env.human();
    let h2 = env.human();
    let backup_req = HumanBackupRequest::default();
    let purge_req = HumanPurgeRequest {
        target,
        plan_token: plan.plan_token,
    };
    let (backup_out, purge_out) = tokio::join!(h1.backup(&backup_req), h2.purge(&purge_req));
    let backup_out = backup_out.unwrap();
    let purge_out = purge_out.unwrap();
    assert!(matches!(backup_out.outcome, BackupOutcome::Created(_)));
    assert!(matches!(purge_out.outcome, PurgeOutcome::Purged(_)));
    assert!(
        purge_out.cleanup.as_ref().is_some_and(|c| c.complete),
        "cleanup must complete: {:?}",
        purge_out.cleanup
    );

    let _ = human.shutdown().await.unwrap();
    assert!(daemon.wait_exit(Duration::from_secs(5)).success());

    assert_no_bytes_under(env.paths.root(), &[canary]);
}

#[tokio::test]
async fn sigterm_releases_socket_and_lock_and_sigkill_preserves_data_on_restart() {
    let env = TestEnv::new("sbd7");
    let cwd = env.home.join("repo-sig").to_str().unwrap().to_string();

    // 1. Start daemon #1, write & approve m1, then send SIGTERM.
    let mut d1 = env.spawn_daemon(false, None);
    let agent = env.agent();
    let human = env.human();
    wait_daemon_ready(&human).await;
    wait_index_ready(&human).await;
    let pid1 = d1.pid();

    let RememberOutcome::Written { state: m1, .. } = agent
        .remember(&sample_remember_req(
            &cwd,
            "Survives SIGTERM",
            "SIGTERM_DATA_CANARY_7001",
            Some("sig/one"),
        ))
        .await
        .unwrap()
    else {
        panic!("expected Written m1");
    };
    let rev1 = human.review(&HumanReviewRequest::default()).await.unwrap();
    assert!(matches!(
        human
            .approve(&HumanApproveRequest {
                memory_id: m1.memory_id.clone(),
                version_id: m1.version_id.clone(),
                content_hash: rev1.items[0].head_content_hash,
                supersede_decision: None,
                reason: None,
                expected_state: None,
            })
            .await
            .unwrap(),
        ApproveOutcome::Approved { .. }
    ));

    d1.send_signal(libc::SIGTERM);
    let status1 = d1.wait_exit(Duration::from_secs(5));
    assert!(status1.success(), "SIGTERM must exit cleanly: {status1:?}");
    assert!(
        !env.paths.daemon_socket().exists(),
        "socket must be removed after SIGTERM"
    );

    // 2. Successor daemon #2 starts immediately, sees m1, writes m2, then gets SIGKILL (`kill -9`).
    let mut d2 = env.spawn_daemon(false, None);
    let human2 = env.human();
    let agent2 = env.agent();
    wait_daemon_ready(&human2).await;
    wait_index_ready(&human2).await;
    let hello2 = human2.hello().await.unwrap();
    assert_ne!(hello2.pid, pid1);
    assert_eq!(hello2.pid, d2.pid());

    let RememberOutcome::Written { state: m2, .. } = agent2
        .remember(&sample_remember_req(
            &cwd,
            "Survives SIGKILL",
            "SIGKILL_DATA_CANARY_7002",
            Some("sig/two"),
        ))
        .await
        .unwrap()
    else {
        panic!("expected Written m2");
    };
    let rev2 = human2.review(&HumanReviewRequest::default()).await.unwrap();
    assert!(matches!(
        human2
            .approve(&HumanApproveRequest {
                memory_id: m2.memory_id.clone(),
                version_id: m2.version_id.clone(),
                content_hash: rev2.items[0].head_content_hash,
                supersede_decision: None,
                reason: None,
                expected_state: None,
            })
            .await
            .unwrap(),
        ApproveOutcome::Approved { .. }
    ));

    d2.send_signal(libc::SIGKILL);
    let status2 = d2.wait_exit(Duration::from_secs(5));
    assert!(!status2.success());

    // 3. Daemon #3 cleans up stale socket and recovers all committed data intact.
    let mut d3 = env.spawn_daemon(false, None);
    let human3 = env.human();
    wait_daemon_ready(&human3).await;
    wait_index_ready(&human3).await;

    for (mid, expected_body) in [
        (&m1.memory_id, "SIGTERM_DATA_CANARY_7001"),
        (&m2.memory_id, "SIGKILL_DATA_CANARY_7002"),
    ] {
        let opened = human3
            .open(&HumanOpenRequest {
                target: OpenTarget::Memory {
                    memory_id: mid.clone(),
                    version_id: None,
                },
                include_human_only_states: true,
            })
            .await
            .unwrap();
        assert!(matches!(
            opened,
            OpenOutcome::Memory(ref d) if d.version.body == expected_body
        ));
    }

    let RecallOutcome::Ok(res) = human3
        .recall(&RecallRequest {
            queries: vec!["SIGKILL_DATA_CANARY_7002".to_string()],
            ..RecallRequest::default()
        })
        .await
        .unwrap()
    else {
        panic!("expected Ok recall after kill -9 recovery");
    };
    assert!(res.hits.iter().any(|h| matches!(
        &h.item,
        RecallHitItem::Memory(m) if m.memory_id == m2.memory_id
    )));

    d3.stop();
}

#[tokio::test]
async fn daemon_logs_never_contain_memory_body_title_quote_query_or_bad_request_text() {
    let env = TestEnv::new("sbd8");
    let cwd = env.home.join("repo-logs").to_str().unwrap().to_string();

    let title_canary = "LOG_LEAK_TITLE_CANARY_3012";
    let body_canary = "LOG_LEAK_BODY_CANARY_3011";
    let quote_canary = "LOG_LEAK_QUOTE_CANARY_3013";
    let query_canary = "LOG_LEAK_QUERY_CANARY_3014";
    let bad_req_canary = "LOG_LEAK_BADREQ_CANARY_3015";

    // Run `--detached` with `RUST_LOG=info` so tracing writes to `<root>/run/memoryd.log`.
    let mut daemon = env.spawn_daemon(true, Some("info"));
    let agent = env.agent();
    let human = env.human();
    wait_daemon_ready(&human).await;
    wait_index_ready(&human).await;

    let mut req = sample_remember_req(&cwd, title_canary, body_canary, Some("log/canary"));
    req.quote = Some(quote_canary.to_string());
    let RememberOutcome::Written { state: mem, .. } = agent.remember(&req).await.unwrap() else {
        panic!("expected Written");
    };

    let rev = human.review(&HumanReviewRequest::default()).await.unwrap();
    let _ = human
        .approve(&HumanApproveRequest {
            memory_id: mem.memory_id.clone(),
            version_id: mem.version_id.clone(),
            content_hash: rev.items[0].head_content_hash,
            supersede_decision: None,
            reason: None,
            expected_state: None,
        })
        .await
        .unwrap();

    let _ = agent
        .bootstrap(&AgentBootstrapRequest {
            context: sample_context(&cwd),
            project: BootstrapProjectSelector::Current,
            token_budget: None,
        })
        .await
        .unwrap();

    let _ = agent
        .recall(&AgentRecallRequest {
            context: sample_context(&cwd),
            queries: vec![query_canary.to_string(), body_canary.to_string()],
            layer: RecallLayer::All,
            project: ReadProjectSelector::All,
            after: None,
            before: None,
            as_of: None,
            include_current_session: true,
            limit: 10,
            cursor: None,
            caller: None,
        })
        .await
        .unwrap();

    let _ = agent
        .open(&AgentOpenRequest {
            context: sample_context(&cwd),
            target: OpenTarget::Memory {
                memory_id: mem.memory_id.clone(),
                version_id: None,
            },
        })
        .await
        .unwrap();

    // Send an invalid JSON request embedding `bad_req_canary`.
    let sock = env.paths.validated_daemon_socket().unwrap();
    let bad_body = format!("{{\"bad\":\"{bad_req_canary}\",");
    let raw_req = format!(
        "POST {} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        routes::AGENT_REMEMBER,
        bad_body.len(),
        bad_body
    );
    let (status, _) = raw_uds_http(sock, raw_req).await;
    assert_eq!(status, 400);

    let _ = human.status().await.unwrap();
    let _ = human.backup(&HumanBackupRequest::default()).await.unwrap();

    let target = PurgeTarget::Memory(mem.memory_id);
    if let PurgePlanOutcome::Planned(plan) = human
        .purge_plan(&HumanPurgePlanRequest {
            target: target.clone(),
        })
        .await
        .unwrap()
        .outcome
    {
        let _ = human
            .purge(&HumanPurgeRequest {
                target,
                plan_token: plan.plan_token,
            })
            .await
            .unwrap();
    }

    let _ = human.shutdown().await.unwrap();
    assert!(daemon.wait_exit(Duration::from_secs(5)).success());

    let log_path = env.paths.run_dir().join(DAEMON_LOG_FILENAME);
    let log_text = fs::read_to_string(&log_path).expect("daemon log must exist");
    assert!(
        !log_text.is_empty(),
        "expected info logs to be written to {}",
        log_path.display()
    );
    for canary in [
        title_canary,
        body_canary,
        quote_canary,
        query_canary,
        bad_req_canary,
    ] {
        assert!(
            !log_text.contains(canary),
            "daemon log leaked {canary:?}: {log_text}"
        );
    }
}

const PIPELINE_CLAUDE_SESSION: &str = "abababab-abab-4bab-8bab-abababababab";

/// A message sent just now: a quote matches only what was said within the last 24 hours.
fn claude_user_line(cwd: &str, uuid: &str, text: &str) -> String {
    common::claude_user_line(cwd, PIPELINE_CLAUDE_SESSION, uuid, text)
}

async fn recall_events(human: &HumanClient, query: &str) -> Vec<EventId> {
    let RecallOutcome::Ok(found) = human
        .recall(&RecallRequest {
            queries: vec![query.to_string()],
            layer: RecallLayer::Transcripts,
            projects: RecallProjectFilter::All,
            ..RecallRequest::default()
        })
        .await
        .unwrap()
    else {
        panic!("expected RecallOutcome::Ok");
    };
    found
        .hits
        .into_iter()
        .filter_map(|hit| match hit.item {
            RecallHitItem::Event(event) => Some(event.event_id),
            RecallHitItem::Memory(_) => None,
        })
        .collect()
}

async fn bootstrap_text(agent: &AgentClient, cwd: &str) -> String {
    agent
        .bootstrap(&AgentBootstrapRequest {
            context: sample_context(cwd),
            project: BootstrapProjectSelector::Current,
            token_budget: None,
        })
        .await
        .unwrap()
        .text
}

/// The whole way through a real daemon: transcripts on disk become searchable, a quoted memory
/// takes effect by itself, and deleted text stays gone although the vendor's log still has it.
#[tokio::test]
async fn transcripts_reach_memory_and_deleted_text_never_returns() {
    let env = TestEnv::new("sbdp");
    let cwd = env.home.join("repo-pipe").to_str().unwrap().to_string();
    let rule = "Always run PIPELINECANARYRULE before committing.";
    let kept = "PIPELINECANARYKEPT stays in the store.";

    let claude_dir = env.home.join(".claude/projects/-repo-pipe");
    fs::create_dir_all(&claude_dir).unwrap();
    let claude_log = claude_dir.join(format!("{PIPELINE_CLAUDE_SESSION}.jsonl"));
    fs::write(&claude_log, claude_user_line(&cwd, "u-1", kept)).unwrap();
    let codex_dir = env.home.join(".codex/sessions/2026/12/22");
    fs::create_dir_all(&codex_dir).unwrap();
    fs::write(
        codex_dir.join("rollout-2026-12-22T09-00-00-019488a0-0001-7000-8000-000000000001.jsonl"),
        include_str!(
            "../../../fixtures/codex/rollout-2026-12-22T09-00-00-019488a0-0001-7000-8000-000000000001.jsonl"
        ),
    )
    .unwrap();
    let agy_dir = env
        .home
        .join(".gemini/antigravity/brain/agy-demo-1/.system_generated/logs");
    fs::create_dir_all(&agy_dir).unwrap();
    fs::write(
        agy_dir.join("transcript_full.jsonl"),
        include_str!("../../../fixtures/antigravity/multi_turn_full.jsonl"),
    )
    .unwrap();

    let mut daemon = env.spawn_daemon(false, None);
    let (agent, human) = (env.agent(), env.human());
    wait_daemon_ready(&human).await;
    wait_index_ready(&human).await;
    let report = human.scan().await.unwrap();
    assert_eq!(report.source_errors, Vec::new());
    assert_eq!(human.status().await.unwrap().store.sessions, 3);

    // The user states a rule. The agent saves it with the quote, maybe before the log is read.
    let mut log = fs::OpenOptions::new()
        .append(true)
        .open(&claude_log)
        .unwrap();
    log.write_all(claude_user_line(&cwd, "u-2", rule).as_bytes())
        .unwrap();
    drop(log);
    let mut request = sample_remember_req(&cwd, "Rule before commits", rule, Some("commit/check"));
    request.context.native_session_id = Some(PIPELINE_CLAUDE_SESSION.to_string());
    request.quote = Some(rule.to_string());
    let outcome = agent.remember(&request).await.unwrap();
    assert!(matches!(outcome, RememberOutcome::Written { .. }));

    // Nobody asks for a scan: watching the log is enough.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !bootstrap_text(&agent, &cwd).await.contains(rule) {
        assert!(
            Instant::now() < deadline,
            "the quoted rule did not take effect"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // A killed daemon loses nothing and reads nothing twice.
    daemon.send_signal(libc::SIGKILL);
    daemon.wait_exit(Duration::from_secs(5));
    let mut daemon = env.spawn_daemon(false, None);
    wait_daemon_ready(&human).await;
    wait_index_ready(&human).await;
    assert_eq!(human.scan().await.unwrap().batches_ingested, 0);
    assert!(bootstrap_text(&agent, &cwd).await.contains(rule));
    let deadline = Instant::now() + Duration::from_secs(5);
    let events = loop {
        let events = recall_events(&human, "PIPELINECANARYRULE").await;
        if !events.is_empty() || Instant::now() > deadline {
            break events;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(events.len(), 1);

    // Delete the sentence for good. The memory that quotes it goes too.
    let target = PurgeTarget::Event(events[0].clone());
    let plan = human
        .purge_plan(&HumanPurgePlanRequest {
            target: target.clone(),
        })
        .await
        .unwrap();
    let PurgePlanOutcome::Planned(plan) = plan.outcome else {
        panic!("expected Planned");
    };
    assert_eq!((plan.events_to_delete, plan.memories_to_delete), (1, 1));
    let purged = human
        .purge(&HumanPurgeRequest {
            target,
            plan_token: plan.plan_token,
        })
        .await
        .unwrap();
    assert!(matches!(purged.outcome, PurgeOutcome::Purged(_)));
    assert!(purged.cleanup.is_some_and(|cleanup| cleanup.complete));

    // The vendor rewrites its log, so all of it is read again, in a new daemon as well.
    let old = fs::read_to_string(&claude_log).unwrap();
    let first = claude_user_line(&cwd, "u-0", "PIPELINECANARYNEW comes first now.");
    fs::write(&claude_log, format!("{first}{old}")).unwrap();
    human.scan().await.unwrap();
    human.shutdown().await.unwrap();
    assert!(daemon.wait_exit(Duration::from_secs(10)).success());
    let mut daemon = env.spawn_daemon(false, None);
    wait_daemon_ready(&human).await;
    wait_index_ready(&human).await;
    human.scan().await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while recall_events(&human, "PIPELINECANARYNEW").await.is_empty() {
        assert!(Instant::now() < deadline, "the rewritten log was not read");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(recall_events(&human, "PIPELINECANARYKEPT").await.len(), 1);
    assert_eq!(
        recall_events(&human, "PIPELINECANARYRULE").await,
        Vec::new()
    );
    assert!(!bootstrap_text(&agent, &cwd).await.contains(rule));

    human.shutdown().await.unwrap();
    assert!(daemon.wait_exit(Duration::from_secs(10)).success());
    assert_no_bytes_under(env.paths.root(), &["PIPELINECANARYRULE"]);
}

#[tokio::test]
async fn the_review_queue_can_be_read_to_its_end() {
    let env = TestEnv::new("sbdr");
    let cwd = env.home.join("repo-queue").to_str().unwrap().to_string();
    let _daemon = env.spawn_daemon(false, None);
    let (agent, human) = (env.agent(), env.human());
    wait_daemon_ready(&human).await;
    let mut written = Vec::new();
    for topic in ["queue/a", "queue/b", "queue/c", "queue/d", "queue/e"] {
        let request = sample_remember_req(&cwd, topic, &format!("About {topic}."), Some(topic));
        let RememberOutcome::Written { state, .. } = agent.remember(&request).await.unwrap() else {
            panic!("expected Written");
        };
        written.push(state.memory_id);
    }
    written.sort();

    let mut seen = Vec::new();
    let mut request = HumanReviewRequest {
        limit: Some(2),
        ..HumanReviewRequest::default()
    };
    loop {
        let page = human.review(&request).await.unwrap();
        assert!(page.items.len() <= 2);
        // Handling the item the cursor points at must not lose the place.
        if let Some(last) = page.items.last() {
            human
                .dismiss(&HumanDismissRequest {
                    memory_id: last.memory_id.clone(),
                    version_id: last.head_version_id.clone(),
                    reason: None,
                    expected_state: None,
                })
                .await
                .unwrap();
        }
        seen.extend(page.items.into_iter().map(|item| item.memory_id));
        if page.next_cursor.is_none() {
            break;
        }
        request.cursor = page.next_cursor;
    }
    seen.sort();
    assert_eq!(seen, written);

    let left = human.review(&HumanReviewRequest::default()).await.unwrap();
    assert_eq!((left.items.len(), left.total), (2, 2));
    let one = human
        .review(&HumanReviewRequest {
            memory_id: Some(left.items[1].memory_id.clone()),
            ..HumanReviewRequest::default()
        })
        .await
        .unwrap();
    assert_eq!(one.items, left.items[1..]);
    assert_eq!((one.total, one.next_cursor), (1, None));
}
