#![cfg(unix)]
#![allow(clippy::too_many_lines)]

//! Daemon integration tests for Project Page (`/v1/agent/page` and `/v1/human/page`, §9):
//! - Deterministic byte-for-byte output, grouping, sorting, empty groups, rejected, duplicate
//!   titles, embedded Markdown headings & `<siltbed_memory>` tags.
//! - Content authorization for agents (`human_verbatim` quote-only, `handoff` metadata-only,
//!   unapproved handoff excluded) vs full Chinese Markdown with pending count for humans.
//! - Token budget enforcement (default 4000, max 12000, >12000 rejected, tiny budgets never exceeded).
//! - Access tier enforcement (`full`, `write_only`, `human_only`): agent blocked in restricted
//!   modes, human unaffected.
//! - Strictly read-only: never registers new projects.
//! - Hard delete removes memory immediately from both views.
//! - `bootstrap`, `recall`, `open` JSON responses remain byte-for-byte identical before/after `page`.

use std::sync::Arc;

use siltbed_api::agent::AgentClient;
use siltbed_core::api::agent::{
    AgentBootstrapRequest, AgentContext, AgentOpenRequest, AgentPageRequest, AgentRecallRequest,
    AgentRememberRequest,
};
use siltbed_core::api::human::{
    HumanAccessSetRequest, HumanApproveRequest, HumanPageRequest, HumanPinRequest,
    HumanPurgePlanRequest, HumanPurgeRequest, HumanReviewRequest,
};
use siltbed_core::api::memory::{ApproveOutcome, PinOutcome, RememberOutcome};
use siltbed_core::api::purge::{PurgeOutcome, PurgePlanOutcome, PurgeTarget};
use siltbed_core::api::rpc::{BootstrapProjectSelector, OpenTarget, ReadProjectSelector};
use siltbed_core::budget::estimate_tokens;
use siltbed_core::ids::MemoryId;
use siltbed_core::ingest::{NormalizedEvent, SourceCursor};
use siltbed_core::model::{
    AgentAccessMode, AuthorKind, Category, Lifecycle, OriginKind, Scope, Stance, TranscriptRole,
};
use siltbed_core::paths::SiltbedPaths;
use siltbed_core::recall::RecallLayer;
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

fn sample_ctx(cwd: Option<&str>, session: Option<&str>, branch: Option<&str>) -> AgentContext {
    AgentContext {
        provider: "claude_code".into(),
        native_session_id: session.map(str::to_owned),
        t3_thread_id: None,
        cwd: cwd.map(str::to_owned),
        git_remote: None,
        git_common_dir: None,
        git_branch: branch.map(str::to_owned),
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

async fn approve_memory(human: &HumanClient, memory_id: &MemoryId) {
    let rev = human
        .review(&HumanReviewRequest {
            memory_id: Some(memory_id.clone()),
            ..HumanReviewRequest::default()
        })
        .await
        .unwrap();
    let item = rev.items.first().expect("pending review item");
    let out = human
        .approve(&HumanApproveRequest {
            memory_id: item.memory_id.clone(),
            version_id: item.head_version_id.clone(),
            content_hash: item.head_content_hash,
            supersede_decision: None,
            reason: Some("approved in test".into()),
            expected_state: None,
        })
        .await
        .unwrap();
    assert!(matches!(out, ApproveOutcome::Approved { .. }), "{out:?}");
}

fn assert_agent_access_disabled(err: ApiError, forbidden: &[&str]) {
    match err {
        ApiError::Remote {
            status,
            code,
            message,
        } => {
            assert_eq!(status.as_u16(), 403);
            assert_eq!(code, routes::error_codes::AGENT_ACCESS_DISABLED);
            for s in forbidden {
                assert!(!message.contains(s), "leaked '{s}' in error: {message}");
            }
        }
        other => panic!("expected 403 agent_access_disabled, got {other:?}"),
    }
}

#[tokio::test]
async fn page_routes_enforce_auth_determinism_access_tiers_readonly_and_purge() {
    let (_tmp, paths) = short_temp_paths("sbpgd1");
    let cwd_a = "/work/demo-alpha";
    let cwd_b = "/work/demo-beta";
    let verbatim_quote = "Never force-push main; always open a pull request.";

    // Seed two projects and one human L1 event for verbatim verification before starting daemon.
    let (proj_a, proj_b) = {
        let mut truth = TruthStore::open_or_init_at(&paths, 1_700_000_000_000).unwrap();
        let EnsureProjectOutcome::Resolved(pa) = truth
            .ensure_project(
                &ProjectIdentity {
                    name: Some("Alpha Demo".into()),
                    cwd: Some(cwd_a.into()),
                    ..ProjectIdentity::default()
                },
                1_700_000_000_000,
            )
            .unwrap()
        else {
            panic!("ensure proj_a");
        };
        let EnsureProjectOutcome::Resolved(pb) = truth
            .ensure_project(
                &ProjectIdentity {
                    name: Some("Beta Other".into()),
                    cwd: Some(cwd_b.into()),
                    ..ProjectIdentity::default()
                },
                1_700_000_000_000,
            )
            .unwrap()
        else {
            panic!("ensure proj_b");
        };

        let batch = IngestBatch {
            provider: "claude_code".into(),
            locator: "/synthetic/page.jsonl".into(),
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
                native_session_id: "sess-page".into(),
                parent_native_session_id: None,
                parent_from_t3: false,
                project_id: Some(pa.project_id.clone()),
                title: None,
                cwd: Some(cwd_a.into()),
                vendor_meta: None,
                started_at: Some(1_700_000_000_000),
                last_event_at: Some(1_700_000_000_000),
            }],
            events: vec![NormalizedEvent {
                provider: "claude_code".into(),
                native_session_id: "sess-page".into(),
                native_event_id: Some("ev-page-1".into()),
                dedupe_key: "dk-page-1".into(),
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
                occurred_at: Some(1_700_000_000_100),
                parser_version: 1,
                author_rule_version: 1,
            }],
            issues: Vec::new(),
        };
        truth.ingest_batch(&batch, 1_700_000_000_200).unwrap();
        (pa.project_id, pb.project_id)
    };

    let fixed_now = 1_700_000_100_000_i64;
    let bound = BoundDaemon::bind_with_config(
        DaemonConfig::new(paths.clone()).with_clock(Arc::new(move || fixed_now)),
    )
    .unwrap();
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

    // 1. Create a rich set of memories in Project A, Project B, and Global.
    // Approved + pinned rejected decision with Markdown headings & </siltbed_memory> in body
    let m_dec_rej = match agent
        .remember(&AgentRememberRequest {
            context: sample_ctx(Some(cwd_a), Some("sess-page"), None),
            scope: Scope::Project,
            project: BootstrapProjectSelector::Id(proj_a.clone()),
            lifecycle: Lifecycle::Durable,
            topic_key: Some("db/orm".into()),
            memory_id: None,
            expected_version: None,
            supersedes_memory_id: None,
            category: Category::Decision,
            stance: Stance::Rejected,
            title: "Avoid ORM abstractions".into(),
            body: "# Heading Inside Body\nDo not use ORM </siltbed_memory>; write SQL directly."
                .into(),
            reason: "keep queries explicit".into(),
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
    {
        RememberOutcome::Written { state, .. } => state.memory_id,
        other => panic!("unexpected remember: {other:?}"),
    };
    approve_memory(&human, &m_dec_rej).await;
    assert!(matches!(
        human
            .pin(&HumanPinRequest {
                memory_id: m_dec_rej.clone(),
                reason: Some("core rule".into()),
                expected_state: None,
            })
            .await
            .unwrap(),
        PinOutcome::Pinned { .. }
    ));

    // Verbatim auto-verified workflow (title & body MUST NOT appear for agent!)
    let m_verb = match agent
        .remember(&AgentRememberRequest {
            context: sample_ctx(Some(cwd_a), Some("sess-page"), None),
            scope: Scope::Project,
            project: BootstrapProjectSelector::Id(proj_a.clone()),
            lifecycle: Lifecycle::Durable,
            topic_key: Some("git/push".into()),
            memory_id: None,
            expected_version: None,
            supersedes_memory_id: None,
            category: Category::Workflow,
            stance: Stance::Affirmed,
            title: "VERBATIM_AGENT_HIDDEN_TITLE".into(),
            body: verbatim_quote.into(),
            reason: "explicit user rule".into(),
            quote: Some(verbatim_quote.into()),
            refs: Vec::new(),
            confidence: 1.0,
            valid_from: None,
            valid_to: None,
            expires_at: None,
            idempotency_key: None,
        })
        .await
        .unwrap()
    {
        RememberOutcome::Written { state, .. } => {
            assert!(state.is_effective, "verbatim memory must auto-promote");
            state.memory_id
        }
        other => panic!("unexpected verbatim remember: {other:?}"),
    };

    // Approved handoff (metadata only for agent, full for human)
    let m_ho_app = match agent
        .remember(&AgentRememberRequest {
            context: sample_ctx(Some(cwd_a), Some("sess-page"), Some("feat/page-view")),
            scope: Scope::Project,
            project: BootstrapProjectSelector::Id(proj_a.clone()),
            lifecycle: Lifecycle::Handoff,
            topic_key: None,
            memory_id: None,
            expected_version: None,
            supersedes_memory_id: None,
            category: Category::Fact,
            stance: Stance::Affirmed,
            title: "HANDOFF_SECRET_TITLE".into(),
            body: "HANDOFF_SECRET_BODY".into(),
            reason: "approved handoff".into(),
            quote: None,
            refs: Vec::new(),
            confidence: 1.0,
            valid_from: None,
            valid_to: None,
            expires_at: Some(fixed_now + 86_400_000),
            idempotency_key: None,
        })
        .await
        .unwrap()
    {
        RememberOutcome::Written { state, .. } => state.memory_id,
        other => panic!("unexpected handoff remember: {other:?}"),
    };
    approve_memory(&human, &m_ho_app).await;

    // Unapproved (proposed) handoff -> MUST NOT appear in page, counts as pending review!
    let _m_ho_prop = match agent
        .remember(&AgentRememberRequest {
            context: sample_ctx(Some(cwd_a), Some("sess-page"), Some("feat/unapproved")),
            scope: Scope::Project,
            project: BootstrapProjectSelector::Id(proj_a.clone()),
            lifecycle: Lifecycle::Handoff,
            topic_key: None,
            memory_id: None,
            expected_version: None,
            supersedes_memory_id: None,
            category: Category::Fact,
            stance: Stance::Affirmed,
            title: "UNAPPROVED_HANDOFF_NEVER_IN_PAGE".into(),
            body: "Must stay out of page.".into(),
            reason: "wip".into(),
            quote: None,
            refs: Vec::new(),
            confidence: 1.0,
            valid_from: None,
            valid_to: None,
            expires_at: Some(fixed_now + 86_400_000),
            idempotency_key: None,
        })
        .await
        .unwrap()
    {
        RememberOutcome::Written { state, .. } => state.memory_id,
        other => panic!("unexpected unapproved handoff: {other:?}"),
    };

    // Approved Global preference
    let m_global = match agent
        .remember(&AgentRememberRequest {
            context: sample_ctx(Some(cwd_a), Some("sess-page"), None),
            scope: Scope::Global,
            project: BootstrapProjectSelector::Id(proj_a.clone()),
            lifecycle: Lifecycle::Durable,
            topic_key: Some("style/replies".into()),
            memory_id: None,
            expected_version: None,
            supersedes_memory_id: None,
            category: Category::Preference,
            stance: Stance::Affirmed,
            title: "Reply in concise Chinese".into(),
            body: "Keep explanations direct and concise.".into(),
            reason: "global preference".into(),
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
    {
        RememberOutcome::Written { state, .. } => state.memory_id,
        other => panic!("unexpected global remember: {other:?}"),
    };
    approve_memory(&human, &m_global).await;

    // Approved memory in Project B (must NOT appear in Project A's page!)
    let m_proj_b = match agent
        .remember(&AgentRememberRequest {
            context: sample_ctx(Some(cwd_b), None, None),
            scope: Scope::Project,
            project: BootstrapProjectSelector::Id(proj_b.clone()),
            lifecycle: Lifecycle::Durable,
            topic_key: Some("beta/only".into()),
            memory_id: None,
            expected_version: None,
            supersedes_memory_id: None,
            category: Category::Fact,
            stance: Stance::Affirmed,
            title: "BETA_ONLY_SECRET_FACT".into(),
            body: "Belongs strictly to Beta.".into(),
            reason: "beta fact".into(),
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
    {
        RememberOutcome::Written { state, .. } => state.memory_id,
        other => panic!("unexpected proj_b remember: {other:?}"),
    };
    approve_memory(&human, &m_proj_b).await;

    let status_seq = human.status().await.unwrap().store.latest_seq;
    wait_index_ready(&human, status_seq).await;

    // Snapshot baseline bootstrap/recall/open JSON before calling page.
    let boot_before = serde_json::to_string(
        &agent
            .bootstrap(&AgentBootstrapRequest {
                context: sample_ctx(Some(cwd_a), Some("sess-page"), None),
                project: BootstrapProjectSelector::Current,
                token_budget: None,
            })
            .await
            .unwrap(),
    )
    .unwrap();
    let recall_before = serde_json::to_string(
        &agent
            .recall(&AgentRecallRequest {
                context: sample_ctx(Some(cwd_a), Some("sess-page"), None),
                queries: vec!["ORM".into()],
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
            .unwrap(),
    )
    .unwrap();
    let open_before = serde_json::to_string(
        &agent
            .open(&AgentOpenRequest {
                context: sample_ctx(Some(cwd_a), Some("sess-page"), None),
                target: OpenTarget::Memory {
                    memory_id: m_dec_rej.clone(),
                    version_id: None,
                },
            })
            .await
            .unwrap(),
    )
    .unwrap();

    // 2. Positive control: Beta project page DOES contain BETA_ONLY_SECRET_FACT.
    let beta_page = human
        .page(&HumanPageRequest {
            project: BootstrapProjectSelector::Id(proj_b.clone()),
            ..HumanPageRequest::default()
        })
        .await
        .unwrap();
    assert!(beta_page.text.contains("BETA_ONLY_SECRET_FACT"));

    // 3. Human page for Project A: full Chinese Markdown, pending count = 1, deterministic.
    let human_req = HumanPageRequest {
        project: BootstrapProjectSelector::Current,
        cwd: Some(cwd_a.into()),
        git_remote: None,
        git_common_dir: None,
    };
    let h1 = human.page(&human_req).await.unwrap();
    let h2 = human.page(&human_req).await.unwrap();
    assert_eq!(h1, h2, "human page must be byte-for-byte deterministic");
    assert_eq!(h1.project_id.as_ref(), Some(&proj_a));
    assert_eq!(h1.pending_reviews, Some(1));
    assert!(h1.text.contains("# 项目页：Alpha Demo"));
    assert!(h1.text.contains("[不要采用] [置顶] Avoid ORM abstractions"));
    assert!(h1.text.contains("> # Heading Inside Body"));
    assert!(h1.text.contains("VERBATIM_AGENT_HIDDEN_TITLE"));
    assert!(h1.text.contains("原话生效"));
    assert!(h1.text.contains("HANDOFF_SECRET_TITLE"));
    assert!(h1.text.contains("Reply in concise Chinese"));
    assert!(h1.text.contains("待审记忆：1 条"));
    assert!(!h1.text.contains("UNAPPROVED_HANDOFF_NEVER_IN_PAGE"));
    assert!(!h1.text.contains("BETA_ONLY_SECRET_FACT"));

    // 4. Agent page for Project A: authorized English `<siltbed_memory>`, deterministic, no pending count.
    let agent_req = AgentPageRequest {
        context: sample_ctx(Some(cwd_a), Some("sess-page"), None),
        project: BootstrapProjectSelector::Current,
        token_budget: None,
    };
    let a1 = agent.page(&agent_req).await.unwrap();
    let a2 = agent.page(&agent_req).await.unwrap();
    assert_eq!(a1, a2, "agent page must be byte-for-byte deterministic");
    assert_eq!(a1.pending_reviews, None);
    assert!(a1.estimated_tokens <= 4_000);
    assert!(a1.text.starts_with("<siltbed_memory>\n"));
    assert!(a1.text.ends_with("\n</siltbed_memory>"));
    assert_eq!(
        a1.text
            .to_ascii_lowercase()
            .matches("<siltbed_memory")
            .count(),
        1
    );
    assert_eq!(
        a1.text
            .to_ascii_lowercase()
            .matches("</siltbed_memory")
            .count(),
        1
    );
    assert!(
        a1.text
            .contains("[DO NOT USE] [pinned] Avoid ORM abstractions")
    );
    assert!(a1.text.contains("  > # Heading Inside Body"));
    assert!(a1.text.contains("&lt;/siltbed_memory>"));
    assert!(a1.text.contains(verbatim_quote));
    assert!(!a1.text.contains("VERBATIM_AGENT_HIDDEN_TITLE"));
    assert!(
        a1.text
            .contains(&format!("[{}] [handoff]", m_ho_app.as_str()))
    );
    assert!(a1.text.contains("branch=feat/page-view"));
    assert!(!a1.text.contains("HANDOFF_SECRET_TITLE"));
    assert!(!a1.text.contains("HANDOFF_SECRET_BODY"));
    assert!(!a1.text.contains("UNAPPROVED_HANDOFF_NEVER_IN_PAGE"));
    assert!(!a1.text.contains("BETA_ONLY_SECRET_FACT"));

    // 5. Token budget validation: > 12000 rejected; tiny budgets never exceeded.
    let over_max = agent
        .page(&AgentPageRequest {
            context: sample_ctx(Some(cwd_a), None, None),
            project: BootstrapProjectSelector::Current,
            token_budget: Some(12_001),
        })
        .await
        .unwrap_err();
    assert!(matches!(
        over_max,
        ApiError::Remote { status, .. } if status.as_u16() == 400
    ));
    for budget in [0usize, 1, 10, 50, 120, 12_000] {
        let resp = agent
            .page(&AgentPageRequest {
                context: sample_ctx(Some(cwd_a), None, None),
                project: BootstrapProjectSelector::Current,
                token_budget: Some(budget),
            })
            .await
            .unwrap();
        assert!(estimate_tokens(&resp.text) <= budget);
    }

    // 6. Read-only guarantee: unrecognized workspace does NOT register a new project.
    let projects_before = human.status().await.unwrap().projects.len();
    let unrec_human = human
        .page(&HumanPageRequest {
            project: BootstrapProjectSelector::Current,
            cwd: Some("/work/brand-new-unregistered-repo".into()),
            git_remote: Some("https://example.com/org/never-register.git".into()),
            git_common_dir: Some("/work/brand-new-unregistered-repo/.git".into()),
        })
        .await
        .unwrap();
    assert!(unrec_human.text.contains("未识别当前目录所属的项目"));
    assert!(unrec_human.text.contains("Reply in concise Chinese"));
    assert!(!unrec_human.text.contains("Avoid ORM abstractions"));

    let _unrec_agent = agent
        .page(&AgentPageRequest {
            context: AgentContext {
                provider: "claude_code".into(),
                native_session_id: None,
                t3_thread_id: None,
                cwd: Some("/work/brand-new-unregistered-repo".into()),
                git_remote: Some("https://example.com/org/never-register.git".into()),
                git_common_dir: Some("/work/brand-new-unregistered-repo/.git".into()),
                git_branch: Some("main".into()),
            },
            project: BootstrapProjectSelector::Current,
            token_budget: None,
        })
        .await
        .unwrap();
    let projects_after = human.status().await.unwrap().projects.len();
    assert_eq!(
        projects_before, projects_after,
        "page must never register new projects"
    );

    // 7. Verify bootstrap, recall, open are byte-for-byte identical after calling page.
    let boot_after = serde_json::to_string(
        &agent
            .bootstrap(&AgentBootstrapRequest {
                context: sample_ctx(Some(cwd_a), Some("sess-page"), None),
                project: BootstrapProjectSelector::Current,
                token_budget: None,
            })
            .await
            .unwrap(),
    )
    .unwrap();
    let recall_after = serde_json::to_string(
        &agent
            .recall(&AgentRecallRequest {
                context: sample_ctx(Some(cwd_a), Some("sess-page"), None),
                queries: vec!["ORM".into()],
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
            .unwrap(),
    )
    .unwrap();
    let open_after = serde_json::to_string(
        &agent
            .open(&AgentOpenRequest {
                context: sample_ctx(Some(cwd_a), Some("sess-page"), None),
                target: OpenTarget::Memory {
                    memory_id: m_dec_rej.clone(),
                    version_id: None,
                },
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(boot_before, boot_after);
    assert_eq!(recall_before, recall_after);
    assert_eq!(open_before, open_after);

    // 8. Access-tier enforcement: write_only and human_only block agent page, human still works.
    for mode in [AgentAccessMode::WriteOnly, AgentAccessMode::HumanOnly] {
        human
            .access_set(&HumanAccessSetRequest {
                agent_mode: Some(mode),
                require_terminal: None,
            })
            .await
            .unwrap();

        let err = agent.page(&agent_req).await.unwrap_err();
        assert_agent_access_disabled(err, &["Alpha Demo", "Avoid ORM", verbatim_quote]);

        let h_still = human.page(&human_req).await.unwrap();
        assert_eq!(h_still.text, h1.text);
    }

    // Restore Full mode and verify hard delete removes memory immediately from both views.
    human
        .access_set(&HumanAccessSetRequest {
            agent_mode: Some(AgentAccessMode::Full),
            require_terminal: None,
        })
        .await
        .unwrap();

    let purge_target = PurgeTarget::Memory(m_verb.clone());
    let plan = human
        .purge_plan(&HumanPurgePlanRequest {
            target: purge_target.clone(),
        })
        .await
        .unwrap();
    let PurgePlanOutcome::Planned(planned) = plan.outcome else {
        panic!("expected purge plan");
    };
    let purged = human
        .purge(&HumanPurgeRequest {
            target: purge_target,
            plan_token: planned.plan_token,
        })
        .await
        .unwrap();
    assert!(matches!(purged.outcome, PurgeOutcome::Purged(_)));

    let a_after_purge = agent.page(&agent_req).await.unwrap();
    let h_after_purge = human.page(&human_req).await.unwrap();
    assert!(!a_after_purge.text.contains(m_verb.as_str()));
    assert!(!a_after_purge.text.contains(verbatim_quote));
    assert!(!h_after_purge.text.contains(m_verb.as_str()));
    assert!(!h_after_purge.text.contains("VERBATIM_AGENT_HIDDEN_TITLE"));
    // Other memories remain intact.
    assert!(a_after_purge.text.contains("Avoid ORM abstractions"));
    assert!(h_after_purge.text.contains("Avoid ORM abstractions"));

    let _ = tx.send(());
    server.await.unwrap();
}
