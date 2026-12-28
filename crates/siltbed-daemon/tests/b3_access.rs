#![cfg(unix)]
#![allow(clippy::too_many_lines)]

//! Integration tests for B3 step 1 daemon access-tier enforcement (§3.5):
//! - Complete 3-mode × 5-agent-route matrix + `/v1/agent/access` + unlisted `/v1/agent/*` default
//! - Known-ID `open` rejected after disabling read access
//! - Fail-closed startup to `human_only` when `access_policy` cannot be read
//! - `write_only` `remember`: 4-case byte-for-byte identical response (new, duplicate, conflict,
//!   purged), quote moved to reason without evidence or auto-promotion, `read_access_required`,
//!   request-only validation preserved, DB-dependent validation collapsed to `Submitted`
//! - `/v1/human/agent_bootstrap` & `/v1/human/agent_recall` unaffected by mode and never register projects

use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;

use siltbed_api::agent::AgentClient;
use siltbed_core::api::agent::{
    AgentArchiveRequest, AgentBootstrapRequest, AgentContext, AgentOpenRequest, AgentRecallRequest,
    AgentRememberRequest,
};
use siltbed_core::api::human::{
    HumanAccessSetRequest, HumanApproveRequest, HumanOpenRequest, HumanPurgePlanRequest,
    HumanPurgeRequest, HumanReviewRequest,
};
use siltbed_core::api::memory::{ApproveOutcome, RememberOutcome, ValidationFailure};
use siltbed_core::api::purge::{PurgeOutcome, PurgePlanOutcome, PurgeTarget};
use siltbed_core::api::rpc::{
    BootstrapProjectSelector, ErrorEnvelope, OpenOutcome, OpenTarget, ReadProjectSelector,
};
use siltbed_core::api::search::RecallOutcome;
use siltbed_core::ids::{EventId, MemoryId, ProjectId, VersionId};
use siltbed_core::ingest::{NormalizedEvent, SourceCursor};
use siltbed_core::model::{
    AgentAccessMode, AuthorKind, Category, DomainError, HeadState, Lifecycle, MAX_REASON_CHARS,
    OriginKind, Scope, Stance, TranscriptRole,
};
use siltbed_core::paths::SiltbedPaths;
use siltbed_daemon::{BoundDaemon, DaemonConfig};
use siltbed_human_api::HumanClient;
use siltbed_rpc::{ApiError, routes};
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

fn assert_agent_access_disabled(err: ApiError, forbidden_substrings: &[&str]) {
    match err {
        ApiError::Remote {
            status,
            code,
            message,
        } => {
            assert_eq!(status.as_u16(), 403);
            assert_eq!(code, routes::error_codes::AGENT_ACCESS_DISABLED);
            let lower = message.to_ascii_lowercase();
            assert!(!lower.contains("human_only") && !lower.contains("write_only"));
            for s in forbidden_substrings {
                assert!(
                    !message.contains(s),
                    "error message leaked '{s}': {message}"
                );
            }
        }
        other => panic!("expected 403 agent_access_disabled, got {other:?}"),
    }
}

fn sample_ctx(cwd: Option<&str>, session: Option<&str>) -> AgentContext {
    AgentContext {
        provider: "claude_code".into(),
        native_session_id: session.map(str::to_owned),
        t3_thread_id: None,
        cwd: cwd.map(str::to_owned),
        git_remote: None,
        git_common_dir: None,
        git_branch: None,
    }
}

#[allow(clippy::too_many_arguments)]
fn sample_remember(
    cwd: Option<&str>,
    session: Option<&str>,
    scope: Scope,
    project: BootstrapProjectSelector,
    topic_key: Option<&str>,
    title: &str,
    body: &str,
    quote: Option<&str>,
) -> AgentRememberRequest {
    AgentRememberRequest {
        context: sample_ctx(cwd, session),
        scope,
        project,
        lifecycle: Lifecycle::Durable,
        topic_key: topic_key.map(str::to_owned),
        memory_id: None,
        expected_version: None,
        supersedes_memory_id: None,
        category: Category::Workflow,
        stance: Stance::Affirmed,
        title: title.into(),
        body: body.into(),
        reason: "synthetic test reason".into(),
        quote: quote.map(str::to_owned),
        refs: Vec::new(),
        confidence: 1.0,
        valid_from: None,
        valid_to: None,
        expires_at: None,
        idempotency_key: None,
    }
}

async fn wait_index_ready(human: &HumanClient, min_seq: i64) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        if let Ok(st) = human.status().await
            && st.index_ready
            && st.index_applied_seq.is_some_and(|s| s >= min_seq)
        {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("index did not catch up to seq {min_seq}");
}

#[tokio::test]
async fn access_mode_matrix_all_five_routes_unlisted_default_and_known_id_open() {
    let (_tmp, paths) = short_temp_paths("sbb3mtx");
    let cwd = "/work/matrix-project";
    let event_quote = "Always run cargo clippy with warnings denied before merging.";

    // Seed an ingested event and project before starting the daemon.
    let event_id: EventId = {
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
            locator: "/synthetic/matrix.jsonl".into(),
            expected_cursor: None,
            next_cursor: SourceCursor {
                byte_offset: 32,
                item: 0,
            },
            fingerprint: None,
            parser_version: 1,
            author_rule_version: 1,
            file: None,
            reread: false,
            sessions: vec![SessionInput {
                native_session_id: "sess-mtx".into(),
                parent_native_session_id: None,
                parent_from_t3: false,
                project_id: Some(proj.project_id),
                title: None,
                cwd: Some(cwd.into()),
                vendor_meta: None,
                started_at: Some(1_000),
                last_event_at: Some(1_000),
            }],
            events: vec![NormalizedEvent {
                provider: "claude_code".into(),
                native_session_id: "sess-mtx".into(),
                native_event_id: Some("ev-mtx-1".into()),
                dedupe_key: "dk-mtx-1".into(),
                ordinal: 0,
                role: TranscriptRole::User,
                author_kind: AuthorKind::Human,
                origin_kind: OriginKind::Direct,
                author_basis: "user_message".into(),
                text: event_quote.into(),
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
        match truth.ingest_batch(&batch, 1_000).unwrap() {
            siltbed_store::IngestOutcome::Applied(rep) => rep.affected_event_ids[0].clone(),
            other => panic!("unexpected ingest outcome: {other:?}"),
        }
    };

    let bound = BoundDaemon::bind_with_config(
        DaemonConfig::new(paths.clone()).with_clock(std::sync::Arc::new(|| 2_000)),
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

    // === Mode 1: FULL ===
    assert_eq!(
        agent.access().await.unwrap().agent_mode,
        AgentAccessMode::Full
    );
    let RememberOutcome::Written { state: mem, .. } = agent
        .remember(&sample_remember(
            Some(cwd),
            Some("sess-mtx"),
            Scope::Project,
            BootstrapProjectSelector::Current,
            Some("matrix/clippy"),
            "Run clippy before merge",
            "Always run clippy with -D warnings.",
            None,
        ))
        .await
        .unwrap()
    else {
        panic!("expected Written in full mode");
    };
    let review = human
        .review(&HumanReviewRequest {
            memory_id: Some(mem.memory_id.clone()),
            ..HumanReviewRequest::default()
        })
        .await
        .unwrap();
    let ApproveOutcome::Approved { commit_seq, .. } = human
        .approve(&HumanApproveRequest {
            memory_id: mem.memory_id.clone(),
            version_id: mem.version_id.clone(),
            content_hash: review.items[0].head_content_hash,
            supersede_decision: None,
            reason: None,
            expected_state: None,
        })
        .await
        .unwrap()
    else {
        panic!("expected Approved");
    };
    wait_index_ready(&human, commit_seq).await;

    // All 5 agent endpoints succeed in `full`.
    let boot = agent
        .bootstrap(&AgentBootstrapRequest {
            context: sample_ctx(Some(cwd), Some("sess-other")),
            project: BootstrapProjectSelector::Current,
            token_budget: None,
        })
        .await
        .unwrap();
    assert!(boot.text.contains("Run clippy before merge"));

    let rec = agent
        .recall(&AgentRecallRequest {
            context: sample_ctx(Some(cwd), Some("sess-other")),
            queries: vec!["clippy".into()],
            layer: siltbed_core::recall::RecallLayer::All,
            project: ReadProjectSelector::Current,
            after: None,
            before: None,
            as_of: None,
            include_current_session: false,
            limit: 10,
            cursor: None,
            caller: None,
        })
        .await
        .unwrap();
    assert!(matches!(rec, RecallOutcome::Ok(ref r) if !r.hits.is_empty()));

    let opened_mem = agent
        .open(&AgentOpenRequest {
            context: sample_ctx(Some(cwd), None),
            target: OpenTarget::Memory {
                memory_id: mem.memory_id.clone(),
                version_id: None,
            },
        })
        .await
        .unwrap();
    assert!(matches!(opened_mem, OpenOutcome::Memory(_)));

    let opened_ev = agent
        .open(&AgentOpenRequest {
            context: sample_ctx(Some(cwd), None),
            target: OpenTarget::Events {
                event_id: event_id.clone(),
                session_id: None,
                before: 0,
                after: 0,
                text_from: 0,
            },
        })
        .await
        .unwrap();
    assert!(matches!(opened_ev, OpenOutcome::Events(_)));

    // Unlisted `/v1/agent/future_route` passes middleware in `full` -> 404 not_found.
    let (st_unlisted, body_unlisted) =
        raw_uds_post(sock.clone(), "/v1/agent/future_route".into(), "{}".into()).await;
    assert_eq!(st_unlisted, 404, "{body_unlisted}");

    // Archive succeeds (proposes archive on human-approved memory).
    let arch_full = agent
        .archive(&AgentArchiveRequest {
            context: sample_ctx(Some(cwd), None),
            memory_id: mem.memory_id.clone(),
            expected_version: Some(mem.version_id.clone()),
            reason: "test in full".into(),
        })
        .await
        .unwrap();
    assert!(matches!(
        arch_full,
        siltbed_core::api::memory::ArchiveOutcome::ProposedArchive { .. }
    ));

    // === Mode 2: WRITE_ONLY ===
    human
        .access_set(&HumanAccessSetRequest {
            agent_mode: Some(AgentAccessMode::WriteOnly),
            require_terminal: None,
        })
        .await
        .unwrap();
    assert_eq!(
        agent.access().await.unwrap().agent_mode,
        AgentAccessMode::WriteOnly
    );

    let forbidden_leaks = &[cwd, mem.memory_id.as_str(), "Run clippy before merge"];
    assert_agent_access_disabled(
        agent
            .bootstrap(&AgentBootstrapRequest {
                context: sample_ctx(Some(cwd), None),
                project: BootstrapProjectSelector::Current,
                token_budget: None,
            })
            .await
            .unwrap_err(),
        forbidden_leaks,
    );
    assert_agent_access_disabled(
        agent
            .recall(&AgentRecallRequest {
                context: sample_ctx(Some(cwd), None),
                queries: vec!["clippy".into()],
                layer: siltbed_core::recall::RecallLayer::All,
                project: ReadProjectSelector::Current,
                after: None,
                before: None,
                as_of: None,
                include_current_session: false,
                limit: 10,
                cursor: None,
                caller: None,
            })
            .await
            .unwrap_err(),
        forbidden_leaks,
    );
    // Known-ID `open` for both memory and event must be rejected.
    assert_agent_access_disabled(
        agent
            .open(&AgentOpenRequest {
                context: sample_ctx(Some(cwd), None),
                target: OpenTarget::Memory {
                    memory_id: mem.memory_id.clone(),
                    version_id: None,
                },
            })
            .await
            .unwrap_err(),
        forbidden_leaks,
    );
    assert_agent_access_disabled(
        agent
            .open(&AgentOpenRequest {
                context: sample_ctx(Some(cwd), None),
                target: OpenTarget::Events {
                    event_id: event_id.clone(),
                    session_id: None,
                    before: 0,
                    after: 0,
                    text_from: 0,
                },
            })
            .await
            .unwrap_err(),
        forbidden_leaks,
    );
    assert_agent_access_disabled(
        agent
            .archive(&AgentArchiveRequest {
                context: sample_ctx(Some(cwd), None),
                memory_id: mem.memory_id.clone(),
                expected_version: Some(mem.version_id.clone()),
                reason: "blocked in write_only".into(),
            })
            .await
            .unwrap_err(),
        forbidden_leaks,
    );
    // Unlisted `/v1/agent/future_route` defaults to `full`-only -> 403 `agent_access_disabled`.
    let (st_unlisted_wo, body_unlisted_wo) =
        raw_uds_post(sock.clone(), "/v1/agent/future_route".into(), "{}".into()).await;
    assert_eq!(st_unlisted_wo, 403);
    let env_wo: ErrorEnvelope = serde_json::from_str(&body_unlisted_wo).unwrap();
    assert_eq!(
        env_wo.error.code,
        routes::error_codes::AGENT_ACCESS_DISABLED
    );

    // `remember` is allowed in `write_only` and returns `Submitted`.
    let rem_wo = agent
        .remember(&sample_remember(
            Some(cwd),
            Some("sess-wo"),
            Scope::Project,
            BootstrapProjectSelector::Current,
            None,
            "Write-only note",
            "Submitted in write_only mode.",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(rem_wo, RememberOutcome::Submitted);

    // === Mode 3: HUMAN_ONLY ===
    human
        .access_set(&HumanAccessSetRequest {
            agent_mode: Some(AgentAccessMode::HumanOnly),
            require_terminal: None,
        })
        .await
        .unwrap();
    assert_eq!(
        agent.access().await.unwrap().agent_mode,
        AgentAccessMode::HumanOnly
    );

    assert_agent_access_disabled(
        agent
            .bootstrap(&AgentBootstrapRequest {
                context: sample_ctx(Some(cwd), None),
                project: BootstrapProjectSelector::Current,
                token_budget: None,
            })
            .await
            .unwrap_err(),
        forbidden_leaks,
    );
    assert_agent_access_disabled(
        agent
            .recall(&AgentRecallRequest {
                context: sample_ctx(Some(cwd), None),
                queries: vec!["clippy".into()],
                layer: siltbed_core::recall::RecallLayer::All,
                project: ReadProjectSelector::Current,
                after: None,
                before: None,
                as_of: None,
                include_current_session: false,
                limit: 10,
                cursor: None,
                caller: None,
            })
            .await
            .unwrap_err(),
        forbidden_leaks,
    );
    assert_agent_access_disabled(
        agent
            .open(&AgentOpenRequest {
                context: sample_ctx(Some(cwd), None),
                target: OpenTarget::Memory {
                    memory_id: mem.memory_id.clone(),
                    version_id: None,
                },
            })
            .await
            .unwrap_err(),
        forbidden_leaks,
    );
    assert_agent_access_disabled(
        agent
            .open(&AgentOpenRequest {
                context: sample_ctx(Some(cwd), None),
                target: OpenTarget::Events {
                    event_id: event_id.clone(),
                    session_id: None,
                    before: 0,
                    after: 0,
                    text_from: 0,
                },
            })
            .await
            .unwrap_err(),
        forbidden_leaks,
    );
    assert_agent_access_disabled(
        agent
            .remember(&sample_remember(
                Some(cwd),
                None,
                Scope::Global,
                BootstrapProjectSelector::Global,
                None,
                "Blocked in human_only",
                "Should not be written.",
                None,
            ))
            .await
            .unwrap_err(),
        forbidden_leaks,
    );
    assert_agent_access_disabled(
        agent
            .archive(&AgentArchiveRequest {
                context: sample_ctx(Some(cwd), None),
                memory_id: mem.memory_id.clone(),
                expected_version: Some(mem.version_id.clone()),
                reason: "blocked in human_only".into(),
            })
            .await
            .unwrap_err(),
        forbidden_leaks,
    );

    // Human equivalent endpoints still work in `human_only` and NEVER register Git projects!
    let h_boot = human
        .agent_bootstrap(&AgentBootstrapRequest {
            context: AgentContext {
                provider: "claude_code".into(),
                native_session_id: None,
                t3_thread_id: None,
                cwd: Some("/work/never-register-this-repo".into()),
                git_remote: Some("https://example.invalid/org/never-register.git".into()),
                git_common_dir: Some("/work/never-register-this-repo/.git".into()),
                git_branch: Some("main".into()),
            },
            project: BootstrapProjectSelector::Current,
            token_budget: None,
        })
        .await
        .unwrap();
    assert_eq!(h_boot.project_id, None);
    let h_boot_existing = human
        .agent_bootstrap(&AgentBootstrapRequest {
            context: sample_ctx(Some(cwd), None),
            project: BootstrapProjectSelector::Current,
            token_budget: None,
        })
        .await
        .unwrap();
    assert_eq!(h_boot_existing.text, boot.text);

    let h_recall = human
        .agent_recall(&AgentRecallRequest {
            context: sample_ctx(Some(cwd), None),
            queries: vec!["clippy".into()],
            layer: siltbed_core::recall::RecallLayer::All,
            project: ReadProjectSelector::Current,
            after: None,
            before: None,
            as_of: None,
            include_current_session: false,
            limit: 10,
            cursor: None,
            caller: None,
        })
        .await
        .unwrap();
    assert!(matches!(h_recall, RecallOutcome::Ok(ref r) if !r.hits.is_empty()));

    let h_open = human
        .open(&HumanOpenRequest {
            target: OpenTarget::Memory {
                memory_id: mem.memory_id.clone(),
                version_id: None,
            },
            include_human_only_states: true,
        })
        .await
        .unwrap();
    assert!(matches!(h_open, OpenOutcome::Memory(_)));

    // Verify `/v1/human/agent_bootstrap` did NOT register `/work/never-register-this-repo`.
    let st = human.status().await.unwrap();
    assert_eq!(st.projects.len(), 1);

    let _ = tx.send(());
    server.await.unwrap();
}

#[tokio::test]
async fn write_only_remember_indistinguishable_four_cases_no_auto_promote_and_validation() {
    let (_tmp, paths) = short_temp_paths("sbb3wo");
    let cwd = "/work/write-only-project";
    let verbatim_quote = "Always run cargo fmt before pushing any commit.";

    // Seed an ingested human event matching `verbatim_quote`, plus a project and a memory to
    // conflict with and a memory to hard-delete.
    let (existing_topic_id, purged_title, purged_body) = {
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
            locator: "/synthetic/wo.jsonl".into(),
            expected_cursor: None,
            next_cursor: SourceCursor {
                byte_offset: 32,
                item: 0,
            },
            fingerprint: None,
            parser_version: 1,
            author_rule_version: 1,
            file: None,
            reread: false,
            sessions: vec![SessionInput {
                native_session_id: "sess-wo-1".into(),
                parent_native_session_id: None,
                parent_from_t3: false,
                project_id: Some(proj.project_id),
                title: None,
                cwd: Some(cwd.into()),
                vendor_meta: None,
                started_at: Some(1_000),
                last_event_at: Some(1_000),
            }],
            events: vec![NormalizedEvent {
                provider: "claude_code".into(),
                native_session_id: "sess-wo-1".into(),
                native_event_id: Some("ev-wo-1".into()),
                dedupe_key: "dk-wo-1".into(),
                ordinal: 0,
                role: TranscriptRole::User,
                author_kind: AuthorKind::Human,
                origin_kind: OriginKind::Direct,
                author_basis: "user_message".into(),
                text: verbatim_quote.into(),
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
        truth.ingest_batch(&batch, 1_000).unwrap();
        loop {
            if !truth.verify_changed_events(1_100).unwrap().more {
                break;
            }
        }
        (
            "existing/topic".to_string(),
            "Deleted rule".to_string(),
            "Previously hard-deleted body".to_string(),
        )
    };

    let bound = BoundDaemon::bind_with_config(
        DaemonConfig::new(paths.clone()).with_clock(std::sync::Arc::new(|| 2_000)),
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

    // In `full`, create: (a) an existing memory occupying `existing/topic`, and (b) a memory that
    // we then hard-delete so its `dedupe_hash` is tombstoned.
    let RememberOutcome::Written {
        state: existing_mem,
        ..
    } = agent
        .remember(&sample_remember(
            Some(cwd),
            Some("sess-wo-1"),
            Scope::Project,
            BootstrapProjectSelector::Current,
            Some(&existing_topic_id),
            "Existing topic owner",
            "Original topic owner body",
            None,
        ))
        .await
        .unwrap()
    else {
        panic!("expected Written");
    };

    let purged_req = sample_remember(
        Some(cwd),
        Some("sess-wo-1"),
        Scope::Project,
        BootstrapProjectSelector::Current,
        Some("purged/topic"),
        &purged_title,
        &purged_body,
        None,
    );
    let RememberOutcome::Written {
        state: to_purge, ..
    } = agent.remember(&purged_req).await.unwrap()
    else {
        panic!("expected Written");
    };
    let plan = human
        .purge_plan(&HumanPurgePlanRequest {
            target: PurgeTarget::Memory(to_purge.memory_id.clone()),
        })
        .await
        .unwrap();
    let PurgePlanOutcome::Planned(p) = plan.outcome else {
        panic!("expected planned");
    };
    let purged = human
        .purge(&HumanPurgeRequest {
            target: PurgeTarget::Memory(to_purge.memory_id.clone()),
            plan_token: p.plan_token,
        })
        .await
        .unwrap();
    assert!(matches!(purged.outcome, PurgeOutcome::Purged(_)));

    // Switch to `write_only`.
    human
        .access_set(&HumanAccessSetRequest {
            agent_mode: Some(AgentAccessMode::WriteOnly),
            require_terminal: None,
        })
        .await
        .unwrap();

    // 1. Brand new memory with a verbatim `quote` that WOULD auto-promote in `full` mode.
    let new_req = sample_remember(
        Some(cwd),
        Some("sess-wo-1"),
        Scope::Project,
        BootstrapProjectSelector::Current,
        Some("wo/new-rule"),
        "Format before push",
        verbatim_quote,
        Some(verbatim_quote),
    );
    let (s_new, body_new) = raw_uds_post(
        sock.clone(),
        routes::AGENT_REMEMBER.into(),
        serde_json::to_string(&new_req).unwrap(),
    )
    .await;

    // 2. Exact duplicate of the brand-new memory.
    let (s_dup, body_dup) = raw_uds_post(
        sock.clone(),
        routes::AGENT_REMEMBER.into(),
        serde_json::to_string(&new_req).unwrap(),
    )
    .await;

    // 3. Topic conflict with `existing/topic` -> retried without `topic_key` so content is saved!
    let conflict_req = sample_remember(
        Some(cwd),
        Some("sess-wo-1"),
        Scope::Project,
        BootstrapProjectSelector::Current,
        Some(&existing_topic_id),
        "Conflicting topic submission",
        "New content on an occupied topic key must still be saved.",
        None,
    );
    let (s_conflict, body_conflict) = raw_uds_post(
        sock.clone(),
        routes::AGENT_REMEMBER.into(),
        serde_json::to_string(&conflict_req).unwrap(),
    )
    .await;

    // 4. Previously hard-deleted memory (hits `dedupe_hash` tombstone).
    let (s_purged, body_purged) = raw_uds_post(
        sock.clone(),
        routes::AGENT_REMEMBER.into(),
        serde_json::to_string(&purged_req).unwrap(),
    )
    .await;

    // 5. Non-existent explicit project ID (`ProjectNotFound` is DB-dependent -> collapses to Submitted).
    let missing_proj_req = sample_remember(
        None,
        Some("sess-wo-1"),
        Scope::Project,
        BootstrapProjectSelector::Id(ProjectId::from_raw("proj-does-not-exist")),
        None,
        "Unknown project id",
        "Must not reveal project existence.",
        None,
    );
    let (s_missing_proj, body_missing_proj) = raw_uds_post(
        sock.clone(),
        routes::AGENT_REMEMBER.into(),
        serde_json::to_string(&missing_proj_req).unwrap(),
    )
    .await;

    // All five must be HTTP 200 and BYTE-FOR-BYTE identical (`{"outcome":"submitted"}`).
    assert_eq!(s_new, 200);
    assert_eq!(s_dup, 200);
    assert_eq!(s_conflict, 200);
    assert_eq!(s_purged, 200);
    assert_eq!(s_missing_proj, 200);
    assert_eq!(body_new, r#"{"outcome":"submitted"}"#);
    assert_eq!(body_dup, body_new);
    assert_eq!(body_conflict, body_new);
    assert_eq!(body_purged, body_new);
    assert_eq!(body_missing_proj, body_new);

    // Run a collector/verification scan and verify the quote-bearing memory did NOT auto-promote!
    let _ = human.scan().await.unwrap();
    let pending = human.review(&HumanReviewRequest::default()).await.unwrap();
    let fmt_item = pending
        .items
        .iter()
        .find(|i| i.head_title == "Format before push")
        .expect("brand-new write_only memory must be in pending review");
    assert_eq!(fmt_item.head_state, HeadState::Proposed);
    assert_eq!(fmt_item.effective_version_id, None);
    assert!(
        fmt_item.head_evidence.is_empty(),
        "quote must not be stored in memory_evidence under write_only"
    );
    assert!(
        fmt_item.head_reason.contains("unverified")
            && fmt_item.head_reason.contains(verbatim_quote),
        "quote must be appended to reason with unverified note: {}",
        fmt_item.head_reason
    );

    // Confirm the topic-conflict submission was saved (with `topic_key == None`) and did NOT overwrite
    // the original topic owner.
    let conflict_item = pending
        .items
        .iter()
        .find(|i| i.head_title == "Conflicting topic submission")
        .expect("topic-conflict submission must be preserved without topic_key");
    assert_eq!(conflict_item.topic_key, None);
    assert_eq!(conflict_item.head_state, HeadState::Proposed);
    let existing_owner = pending
        .items
        .iter()
        .find(|i| i.memory_id == existing_mem.memory_id)
        .expect("original topic owner still present");
    assert_eq!(
        existing_owner.topic_key.as_deref(),
        Some(existing_topic_id.as_str())
    );

    // Confirm the hard-deleted memory was NOT re-created.
    assert!(
        pending.items.iter().all(|i| i.head_title != purged_title),
        "purged memory must not be re-created"
    );

    // Long quote + secret in quote: redacted BEFORE truncating to MAX_REASON_CHARS!
    let synthetic_secret = "ghp_AbCdEfGhIjKlMnOpQrStUvWxYz0123456789";
    let long_quote = format!("{} {synthetic_secret} {}", "x".repeat(480), "y".repeat(200));
    let long_quote_req = sample_remember(
        Some(cwd),
        Some("sess-wo-1"),
        Scope::Project,
        BootstrapProjectSelector::Current,
        None,
        "Long quote secret redaction",
        "Body for long quote test",
        Some(&long_quote),
    );
    assert_eq!(
        agent.remember(&long_quote_req).await.unwrap(),
        RememberOutcome::Submitted
    );
    let pending_after = human.review(&HumanReviewRequest::default()).await.unwrap();
    let long_item = pending_after
        .items
        .iter()
        .find(|i| i.head_title == "Long quote secret redaction")
        .expect("long quote item saved");
    assert!(long_item.head_reason.chars().count() <= MAX_REASON_CHARS);
    assert!(!long_item.head_reason.contains(synthetic_secret));

    // Requests with `memory_id`, `expected_version`, or `supersedes_memory_id` -> 403 `read_access_required`.
    for mut bad_req in [
        {
            let mut r = sample_remember(
                None,
                None,
                Scope::Global,
                BootstrapProjectSelector::Global,
                None,
                "With memory_id",
                "body",
                None,
            );
            r.memory_id = Some(MemoryId::from_raw("mem-any"));
            r
        },
        {
            let mut r = sample_remember(
                None,
                None,
                Scope::Global,
                BootstrapProjectSelector::Global,
                None,
                "With expected_version",
                "body",
                None,
            );
            r.expected_version = Some(VersionId::from_raw("ver-any"));
            r
        },
        {
            let mut r = sample_remember(
                None,
                None,
                Scope::Global,
                BootstrapProjectSelector::Global,
                None,
                "With supersedes",
                "body",
                None,
            );
            r.supersedes_memory_id = Some(MemoryId::from_raw("mem-any"));
            r
        },
    ] {
        bad_req.reason = "check read_access_required".into();
        let err = agent.remember(&bad_req).await.unwrap_err();
        assert!(
            matches!(err, ApiError::Remote { status, ref code, .. } if status.as_u16() == 403 && code == routes::error_codes::READ_ACCESS_REQUIRED),
            "expected 403 read_access_required, got {err:?}"
        );
    }

    // Request-only rejections still return as normal:
    // (a) empty title
    let empty_title_out = agent
        .remember(&sample_remember(
            None,
            None,
            Scope::Global,
            BootstrapProjectSelector::Global,
            None,
            "   ",
            "body",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(
        empty_title_out,
        RememberOutcome::ValidationFailed(ValidationFailure::Domain(DomainError::EmptyTitle))
    );
    // (b) secret in `topic_key`
    let secret_topic_out = agent
        .remember(&sample_remember(
            None,
            None,
            Scope::Global,
            BootstrapProjectSelector::Global,
            Some("ghp_123456789012345678901234567890123456"),
            "Secret topic",
            "body",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(
        secret_topic_out,
        RememberOutcome::ValidationFailed(ValidationFailure::Domain(
            DomainError::InvalidIdentifier { field: "topic_key" }
        ))
    );
    // (c) unrecognized project (`project_required`)
    let no_proj_err = agent
        .remember(&sample_remember(
            None,
            None,
            Scope::Project,
            BootstrapProjectSelector::Current,
            None,
            "No cwd",
            "body",
            None,
        ))
        .await
        .unwrap_err();
    assert!(
        matches!(no_proj_err, ApiError::Remote { status, ref code, .. } if status.as_u16() == 400 && code == routes::error_codes::PROJECT_REQUIRED),
        "expected 400 project_required, got {no_proj_err:?}"
    );

    let _ = tx.send(());
    server.await.unwrap();
}

#[tokio::test]
async fn daemon_loads_persisted_access_policy_on_startup_before_binding() {
    let (_tmp, paths) = short_temp_paths("sbb3fc");
    {
        let mut store = TruthStore::open_or_init_at(&paths, 1_000).unwrap();
        store
            .set_access_policy(Some(AgentAccessMode::HumanOnly), Some(true), 1_500)
            .unwrap();
    }

    let bound = BoundDaemon::bind(&paths).unwrap();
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

    let policy = human.access().await.unwrap();
    assert_eq!(policy.agent_mode, AgentAccessMode::HumanOnly);
    assert!(policy.require_terminal);
    assert_eq!(
        agent.access().await.unwrap().agent_mode,
        AgentAccessMode::HumanOnly
    );
    assert_agent_access_disabled(
        agent
            .bootstrap(&AgentBootstrapRequest {
                context: sample_ctx(None, None),
                project: BootstrapProjectSelector::Global,
                token_budget: None,
            })
            .await
            .unwrap_err(),
        &[],
    );

    // Ensure `fs` isn't flagged unused.
    assert!(fs::metadata(paths.store_db()).is_ok());

    let _ = tx.send(());
    server.await.unwrap();
}

#[tokio::test]
async fn write_only_distinct_quotes_are_not_deduped_and_never_auto_promote() {
    let (_tmp, paths) = short_temp_paths("sbb3woq");
    let cwd = "/work/write-only-quotes";
    // Use quotes longer than `MAX_REASON_CHARS` whose difference lies strictly past the
    // truncation point, verifying the full redacted quote (not truncated `reason`) drives dedupe.
    let shared_prefix = "Always verify every migration before release. ".repeat(14);
    assert!(shared_prefix.chars().count() > MAX_REASON_CHARS);
    let quote_a = format!("{shared_prefix}Variant Alpha verbatim user wording.");
    let quote_b = format!("{shared_prefix}Variant Beta verbatim user wording.");

    // Ingest both quotes as verified human user messages so background verification WOULD
    // auto-promote them if any `memory_evidence` row were written.
    {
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
            locator: "/synthetic/wo_quotes.jsonl".into(),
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
                native_session_id: "sess-woq".into(),
                parent_native_session_id: None,
                parent_from_t3: false,
                project_id: Some(proj.project_id),
                title: None,
                cwd: Some(cwd.into()),
                vendor_meta: None,
                started_at: Some(1_000),
                last_event_at: Some(1_000),
            }],
            events: vec![
                NormalizedEvent {
                    provider: "claude_code".into(),
                    native_session_id: "sess-woq".into(),
                    native_event_id: Some("ev-woq-1".into()),
                    dedupe_key: "dk-woq-1".into(),
                    ordinal: 0,
                    role: TranscriptRole::User,
                    author_kind: AuthorKind::Human,
                    origin_kind: OriginKind::Direct,
                    author_basis: "user_message".into(),
                    text: quote_a.clone(),
                    actions: Vec::new(),
                    quoted_spans: Vec::new(),
                    t3_quoted_spans: Vec::new(),
                    vendor_meta: serde_json::Value::Null,
                    occurred_at: Some(1_000),
                    parser_version: 1,
                    author_rule_version: 1,
                },
                NormalizedEvent {
                    provider: "claude_code".into(),
                    native_session_id: "sess-woq".into(),
                    native_event_id: Some("ev-woq-2".into()),
                    dedupe_key: "dk-woq-2".into(),
                    ordinal: 1,
                    role: TranscriptRole::User,
                    author_kind: AuthorKind::Human,
                    origin_kind: OriginKind::Direct,
                    author_basis: "user_message".into(),
                    text: quote_b.clone(),
                    actions: Vec::new(),
                    quoted_spans: Vec::new(),
                    t3_quoted_spans: Vec::new(),
                    vendor_meta: serde_json::Value::Null,
                    occurred_at: Some(1_001),
                    parser_version: 1,
                    author_rule_version: 1,
                },
            ],
            issues: Vec::new(),
        };
        truth.ingest_batch(&batch, 1_000).unwrap();
    }

    let bound = BoundDaemon::bind_with_config(
        DaemonConfig::new(paths.clone()).with_clock(std::sync::Arc::new(|| 2_000)),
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

    let human = HumanClient::new(paths.clone());
    human
        .access_set(&HumanAccessSetRequest {
            agent_mode: Some(AgentAccessMode::WriteOnly),
            require_terminal: None,
        })
        .await
        .unwrap();

    let req_a = sample_remember(
        Some(cwd),
        Some("sess-woq"),
        Scope::Project,
        BootstrapProjectSelector::Current,
        None,
        "Verify migrations",
        "Always verify every migration before release.",
        Some(&quote_a),
    );
    let req_b = sample_remember(
        Some(cwd),
        Some("sess-woq"),
        Scope::Project,
        BootstrapProjectSelector::Current,
        None,
        "Verify migrations",
        "Always verify every migration before release.",
        Some(&quote_b),
    );

    let (st_a, body_a) = raw_uds_post(
        sock.clone(),
        routes::AGENT_REMEMBER.into(),
        serde_json::to_string(&req_a).unwrap(),
    )
    .await;
    let (st_b, body_b) = raw_uds_post(
        sock.clone(),
        routes::AGENT_REMEMBER.into(),
        serde_json::to_string(&req_b).unwrap(),
    )
    .await;
    // Submitting `req_a` a second time must be deduplicated while returning the exact same bytes.
    let (st_a_dup, body_a_dup) = raw_uds_post(
        sock.clone(),
        routes::AGENT_REMEMBER.into(),
        serde_json::to_string(&req_a).unwrap(),
    )
    .await;

    assert_eq!(st_a, 200);
    assert_eq!(st_b, 200);
    assert_eq!(st_a_dup, 200);
    assert_eq!(body_a, r#"{"outcome":"submitted"}"#);
    assert_eq!(body_b, body_a);
    assert_eq!(body_a_dup, body_a);

    // Run collector/verification sweep and confirm both distinct-quote entries stay proposed
    // with zero `memory_evidence` rows, while the identical retry created no third row.
    let _ = human.scan().await.unwrap();
    let pending = human.review(&HumanReviewRequest::default()).await.unwrap();
    let matching: Vec<_> = pending
        .items
        .iter()
        .filter(|i| i.head_title == "Verify migrations")
        .collect();
    assert_eq!(
        matching.len(),
        2,
        "expected exactly 2 pending items (distinct quotes kept, duplicate dropped), got {}",
        matching.len()
    );
    for item in matching {
        assert_eq!(item.head_state, HeadState::Proposed);
        assert_eq!(item.effective_version_id, None);
        assert!(
            item.head_evidence.is_empty(),
            "write_only submission must have zero memory_evidence rows"
        );
    }

    let _ = tx.send(());
    server.await.unwrap();
}
