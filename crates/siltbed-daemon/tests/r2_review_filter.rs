#![cfg(unix)]
#![allow(clippy::too_many_lines)]

//! Daemon integration tests for R2 pending review `background_only` filtering, pagination,
//! and per-version `background` provenance in `memory_history` (`docs/REFLECT_PLAN.md` §11.2, §11.4).

use std::collections::BTreeSet;

use siltbed_api::agent::AgentClient;
use siltbed_core::api::agent::{AgentContext, AgentRememberRequest};
use siltbed_core::api::human::{
    HumanMemoryHistoryRequest, HumanReviewRequest, MemoryHistoryOutcome,
};
use siltbed_core::api::memory::RememberOutcome;
use siltbed_core::api::rpc::BootstrapProjectSelector;
use siltbed_core::ingest::{NormalizedEvent, SourceCursor, derive_session_id};
use siltbed_core::model::{
    AuthorKind, Category, Lifecycle, OriginKind, Scope, SourceProvider, Stance, TranscriptRole,
};
use siltbed_core::paths::SiltbedPaths;
use siltbed_core::reflect::{
    ReflectConsentSetRequest, ReflectConsentSource, ReflectEngineKind, ReflectProposalInput,
    WriteReflectProposalsOutcome, WriteReflectProposalsRequest, compute_reflect_engine_id,
};
use siltbed_daemon::{BoundDaemon, DaemonConfig};
use siltbed_human_api::HumanClient;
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

#[tokio::test]
async fn review_background_only_filters_and_paginates_and_history_marks_background_versions() {
    let (_tmp, paths) = short_temp_paths("sbr2rev");
    let cwd = "/work/r2-review-filter";
    let engine_id = compute_reflect_engine_id(
        ReflectEngineKind::ClaudeCode,
        "/usr/local/bin/claude",
        "sonnet",
    );

    let bg_ids = {
        let mut truth = TruthStore::open_or_init_at(&paths, 1_000).unwrap();
        let EnsureProjectOutcome::Resolved(proj) = truth
            .ensure_project(
                &ProjectIdentity {
                    cwd: Some(cwd.to_string()),
                    ..ProjectIdentity::default()
                },
                1_000,
            )
            .unwrap()
        else {
            panic!("expected project");
        };
        let pid = proj.project_id;

        let consent = truth
            .set_reflect_consent(
                &ReflectConsentSetRequest {
                    sources: vec![ReflectConsentSource {
                        provider: SourceProvider::ClaudeCode,
                        engine_id: engine_id.clone(),
                        engine_kind: ReflectEngineKind::ClaudeCode,
                        destination: "claude".to_string(),
                        model: "sonnet".to_string(),
                    }],
                    project_ids: vec![pid.clone()],
                    include_backlog: true,
                    expected_revision: None,
                },
                2_000,
            )
            .unwrap();

        let native_sid = "native-r2-filter-1";
        let sid = derive_session_id("claude_code", native_sid);
        let q1 = "Prefer concise Chinese replies in this repository.";
        let q2 = "Always run cargo fmt before opening a pull request.";
        let q3 = "Keep migration files append-only once released.";
        let batch = IngestBatch {
            provider: "claude_code".into(),
            locator: "/synthetic/r2.jsonl".into(),
            expected_cursor: None,
            next_cursor: SourceCursor {
                byte_offset: 128,
                item: 3,
            },
            fingerprint: None,
            parser_version: 1,
            author_rule_version: 1,
            file: None,
            reread: false,
            sessions: vec![SessionInput {
                native_session_id: native_sid.to_string(),
                parent_native_session_id: None,
                parent_from_t3: false,
                project_id: Some(pid),
                title: Some("R2 filter session".to_string()),
                cwd: Some(cwd.to_string()),
                vendor_meta: None,
                started_at: Some(10_000),
                last_event_at: Some(10_300),
            }],
            events: [
                ("d1", 0, 10_000, q1),
                ("d2", 1, 10_100, q2),
                ("d3", 2, 10_200, q3),
            ]
            .into_iter()
            .map(|(dk, ordinal, ts, text)| NormalizedEvent {
                provider: "claude_code".into(),
                native_session_id: native_sid.to_string(),
                native_event_id: Some(format!("ev-{dk}")),
                dedupe_key: dk.to_string(),
                ordinal,
                role: TranscriptRole::User,
                author_kind: AuthorKind::Human,
                origin_kind: OriginKind::Direct,
                author_basis: "user_message".into(),
                text: text.to_string(),
                actions: Vec::new(),
                quoted_spans: Vec::new(),
                t3_quoted_spans: Vec::new(),
                vendor_meta: serde_json::Value::Null,
                occurred_at: Some(ts),
                parser_version: 1,
                author_rule_version: 1,
            })
            .collect(),
            issues: Vec::new(),
        };
        let event_ids = match truth.ingest_batch(&batch, 11_000).unwrap() {
            siltbed_store::IngestOutcome::Applied(rep) => rep.affected_event_ids,
            other => panic!("unexpected ingest outcome: {other:?}"),
        };
        assert_eq!(event_ids.len(), 3);

        let out = truth
            .write_reflect_proposals(
                &WriteReflectProposalsRequest {
                    session_id: sid,
                    expected_consent_revision: consent.revision,
                    engine_id: engine_id.clone(),
                    seen_messages: vec![],
                    expected_material: None,
                    reflect_run_dir: None,
                    proposals: vec![
                        ReflectProposalInput {
                            event_id: event_ids[0].clone(),
                            category: Category::Preference,
                            stance: Stance::Affirmed,
                            title: "Concise Chinese replies".to_string(),
                            body: "Reply in concise Chinese in this repository.".to_string(),
                            reason: "User stated preference".to_string(),
                            quote: q1.to_string(),
                            supersedes_memory_id: None,
                            expected_target_effective_version: None,
                        },
                        ReflectProposalInput {
                            event_id: event_ids[1].clone(),
                            category: Category::Workflow,
                            stance: Stance::Affirmed,
                            title: "Run cargo fmt".to_string(),
                            body: "Always run cargo fmt before opening a pull request.".to_string(),
                            reason: "User stated workflow".to_string(),
                            quote: q2.to_string(),
                            supersedes_memory_id: None,
                            expected_target_effective_version: None,
                        },
                        ReflectProposalInput {
                            event_id: event_ids[2].clone(),
                            category: Category::Decision,
                            stance: Stance::Affirmed,
                            title: "Append-only migrations".to_string(),
                            body: "Keep migration files append-only once released.".to_string(),
                            reason: "User stated decision".to_string(),
                            quote: q3.to_string(),
                            supersedes_memory_id: None,
                            expected_target_effective_version: None,
                        },
                    ],
                },
                20_000,
            )
            .unwrap();
        let WriteReflectProposalsOutcome::Committed(report) = out else {
            panic!("expected committed reflect proposals, got {out:?}");
        };
        assert_eq!(report.written.len(), 3);
        report
            .written
            .into_iter()
            .map(|w| w.memory_id)
            .collect::<Vec<_>>()
    };

    let bound = BoundDaemon::bind_with_config(DaemonConfig::new(paths.clone())).unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        bound
            .serve_until(async move {
                let _ = shutdown_rx.await;
            })
            .await
            .unwrap();
    });
    let agent = AgentClient::new(paths.clone());
    let human = HumanClient::new(paths.clone());

    // Interleave two normal (non-background) pending proposals via agent.
    let mut normal_ids = Vec::new();
    for (idx, title) in ["Normal pending 1", "Normal pending 2"].iter().enumerate() {
        let RememberOutcome::Written { state, .. } = agent
            .remember(&AgentRememberRequest {
                context: AgentContext {
                    provider: "claude_code".into(),
                    native_session_id: Some(format!("normal-sess-{idx}")),
                    cwd: Some(cwd.into()),
                    git_remote: None,
                    git_common_dir: None,
                    git_branch: None,
                    t3_thread_id: None,
                },
                scope: Scope::Project,
                project: BootstrapProjectSelector::Current,
                lifecycle: Lifecycle::Durable,
                topic_key: None,
                category: Category::Decision,
                stance: Stance::Affirmed,
                title: (*title).to_string(),
                body: format!("Normal body {idx}"),
                reason: "agent proposal".to_string(),
                quote: None,
                refs: Vec::new(),
                confidence: 1.0,
                memory_id: None,
                expected_version: None,
                supersedes_memory_id: None,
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
        normal_ids.push(state.memory_id);
    }

    // 1. Unfiltered review returns all 5 items (3 background + 2 normal).
    let all = human.review(&HumanReviewRequest::default()).await.unwrap();
    assert_eq!(all.total, 5);
    assert_eq!(all.items.len(), 5);
    let bg_count = all.items.iter().filter(|i| i.background).count();
    assert_eq!(bg_count, 3);

    // 2. Filtered review (`background_only: true`) returns ONLY the 3 background items and
    //    paginates cleanly one item per page without duplicates or gaps.
    let mut cursor = None;
    let mut seen = BTreeSet::new();
    let mut pages = 0usize;
    loop {
        let page = human
            .review(&HumanReviewRequest {
                background_only: true,
                limit: Some(1),
                cursor: cursor.clone(),
                ..HumanReviewRequest::default()
            })
            .await
            .unwrap();
        assert_eq!(
            page.total, 3,
            "filtered total must count only background items"
        );
        pages += 1;
        assert!(pages <= 5, "pagination must terminate");
        for item in &page.items {
            assert!(
                item.background,
                "filtered page must contain only background items"
            );
            assert!(
                seen.insert(item.memory_id.clone()),
                "duplicate memory across background_only pages"
            );
        }
        if page.next_cursor.is_none() {
            break;
        }
        cursor = page.next_cursor;
    }
    let expected_bg: BTreeSet<_> = bg_ids.iter().cloned().collect();
    assert_eq!(seen, expected_bg);

    // 3. `memory_history` marks background versions with `background = true` and normal ones `false`.
    let bg_hist = human
        .memory_history(&HumanMemoryHistoryRequest {
            memory_id: bg_ids[0].clone(),
            version_id: None,
        })
        .await
        .unwrap();
    let MemoryHistoryOutcome::Found(bg_hist) = bg_hist else {
        panic!("expected background memory history");
    };
    assert_eq!(bg_hist.versions.len(), 1);
    assert!(bg_hist.versions[0].background);

    let normal_hist = human
        .memory_history(&HumanMemoryHistoryRequest {
            memory_id: normal_ids[0].clone(),
            version_id: None,
        })
        .await
        .unwrap();
    let MemoryHistoryOutcome::Found(normal_hist) = normal_hist else {
        panic!("expected normal memory history");
    };
    assert_eq!(normal_hist.versions.len(), 1);
    assert!(!normal_hist.versions[0].background);

    let _ = shutdown_tx.send(());
    let _ = server.await;
}

#[tokio::test]
async fn review_consent_revision_at_write() {
    use siltbed_core::api::human::{
        HumanReflectConsentSetRequest, HumanReflectConsentSetSource, HumanReflectRequest,
    };
    let (_tmp, paths) = short_temp_paths("sbr2cas");
    let project_id = {
        let mut truth = TruthStore::open_or_init_at(&paths, 1000).unwrap();
        let EnsureProjectOutcome::Resolved(proj) = truth
            .ensure_project(
                &ProjectIdentity {
                    cwd: Some("/work/test".into()),
                    ..Default::default()
                },
                1000,
            )
            .unwrap()
        else {
            panic!()
        };
        proj.project_id
    };
    std::fs::write(
        paths.config_file(),
        "version=1\n[reflect]\ncodex='fake'\n[reflect.engines.fake]\nkind='codex'\nprogram='/no/such/fake'\n",
    )
    .unwrap();
    let bound = BoundDaemon::bind_with_config(DaemonConfig::new(paths.clone())).unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        bound
            .serve_until(async move {
                let _ = shutdown_rx.await;
            })
            .await
            .unwrap();
    });
    let human = HumanClient::new(paths.clone());
    let req = HumanReflectRequest::default();
    let first = human.reflect(&req).await.unwrap().status;
    let initial_grant = HumanReflectConsentSetRequest {
        sources: vec![HumanReflectConsentSetSource {
            provider: SourceProvider::Codex,
            engine_id: first.sources[0].engine_id.clone(),
        }],
        project_ids: vec![project_id.clone()],
        include_backlog: false,
        expected_revision: first.consent_revision,
    };
    human.reflect_consent_set(&initial_grant).await.unwrap();
    // Client finishes last pre-write check. Another client revokes before the request lands.
    let checked = human.reflect(&req).await.unwrap().status;
    let revoked = HumanClient::new(paths)
        .reflect_consent_revoke()
        .await
        .unwrap();
    assert!(revoked.active.is_none() && revoked.revision > checked.consent_revision);
    let stale_grant = HumanReflectConsentSetRequest {
        sources: vec![HumanReflectConsentSetSource {
            provider: SourceProvider::Codex,
            engine_id: first.sources[0].engine_id.clone(),
        }],
        project_ids: vec![project_id],
        include_backlog: false,
        expected_revision: checked.consent_revision,
    };
    let late = human.reflect_consent_set(&stale_grant).await;
    let after = human.reflect(&req).await.unwrap().status;
    shutdown_tx.send(()).unwrap();
    server.await.unwrap();
    assert!(
        matches!(
            &late,
            Err(siltbed_rpc::ApiError::Remote { code, .. })
                if code == siltbed_rpc::routes::error_codes::CONSENT_CHANGED
        ) && after.consent.is_none()
            && after.consent_revision == revoked.revision,
        "checked {}, revoked {}, late={late:?}, after revision {}, active={}",
        checked.consent_revision,
        revoked.revision,
        after.consent_revision,
        after.consent.is_some()
    );
}

#[tokio::test]
async fn review_embedding_consent_revision_at_write() {
    use siltbed_core::api::human::{HumanEmbeddingConsentRequest, HumanEmbeddingConsentSetRequest};
    let (_tmp, paths) = short_temp_paths("sbr2ecas");
    let project_id = {
        let mut truth = TruthStore::open_or_init_at(&paths, 1000).unwrap();
        let EnsureProjectOutcome::Resolved(proj) = truth
            .ensure_project(
                &ProjectIdentity {
                    cwd: Some("/work/embed-cas".into()),
                    ..Default::default()
                },
                1000,
            )
            .unwrap()
        else {
            panic!()
        };
        proj.project_id
    };
    let bound = BoundDaemon::bind_with_config(DaemonConfig::new(paths.clone())).unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        bound
            .serve_until(async move {
                let _ = shutdown_rx.await;
            })
            .await
            .unwrap();
    });
    let human = HumanClient::new(paths.clone());
    let read_req = HumanEmbeddingConsentRequest {
        project_ids: Some(vec![project_id.clone()]),
        cwd: None,
        git_remote: None,
        git_common_dir: None,
        include_events: false,
    };
    let first = human.embedding_consent(&read_req).await.unwrap();
    let base_req = HumanEmbeddingConsentSetRequest {
        spec_id: "a".repeat(64),
        endpoint: "https://api.example.com/v1".to_string(),
        model: "embed-v1".to_string(),
        project_ids: vec![project_id.clone()],
        include_events: false,
        expected_revision: Some(first.revision),
    };
    human.embedding_consent_set(&base_req).await.unwrap();
    let checked = human.embedding_consent(&read_req).await.unwrap();
    let revoked = HumanClient::new(paths)
        .embedding_consent_revoke()
        .await
        .unwrap();
    assert!(revoked.active.is_none() && revoked.revision > checked.revision);

    let stale = HumanEmbeddingConsentSetRequest {
        expected_revision: Some(checked.revision),
        ..base_req.clone()
    };
    let late = human.embedding_consent_set(&stale).await;
    let after = human.embedding_consent(&read_req).await.unwrap();
    assert!(
        matches!(
            &late,
            Err(siltbed_rpc::ApiError::Remote { code, .. })
                if code == siltbed_rpc::routes::error_codes::CONSENT_CHANGED
        ) && after.consent.is_none()
            && after.revision == revoked.revision,
        "checked {}, revoked {}, late={late:?}, after revision {}, active={}",
        checked.revision,
        revoked.revision,
        after.revision,
        after.consent.is_some()
    );

    // Omitting `expected_revision` keeps backwards-compatible unconditional write behavior.
    let compat = HumanEmbeddingConsentSetRequest {
        expected_revision: None,
        ..base_req
    };
    let granted = human.embedding_consent_set(&compat).await.unwrap();
    assert_eq!(granted.revision, revoked.revision + 1);

    shutdown_tx.send(()).unwrap();
    server.await.unwrap();
}
