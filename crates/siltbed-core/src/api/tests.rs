#![allow(clippy::too_many_lines)]

use std::fmt::Debug;
use std::path::PathBuf;

use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

use crate::api::agent::{
    AgentAccessResponse, AgentArchiveRequest, AgentBootstrapRequest, AgentContext,
    AgentOpenRequest, AgentRecallRequest, AgentRememberRequest,
};
use crate::api::backup::{BackupInfo, BackupOutcome, RestoreReport, RotateBackupsReport};
use crate::api::human::{
    AccessPolicy, DaemonStatus, EgressScopeStats, EmbeddingConsent, EmbeddingConsentState,
    EmbeddingQueryState, EmbeddingRemoteStatus, EmbeddingState, EmbeddingStatus,
    HumanAccessSetRequest, HumanApproveRequest, HumanArchiveRequest, HumanBackupRequest,
    HumanBackupResponse, HumanBootstrapRequest, HumanDismissArchiveRequest, HumanDismissRequest,
    HumanDismissSessionRequest, HumanEditRequest, HumanEmbeddingConsentRequest,
    HumanEmbeddingConsentResponse, HumanEmbeddingConsentSetRequest, HumanMemoriesRequest,
    HumanMemoriesResponse, HumanMemoryHistoryRequest, HumanOpenRequest, HumanPinRequest,
    HumanPurgePlanRequest, HumanPurgePlanResponse, HumanPurgeRequest, HumanPurgeResponse,
    HumanRestoreRequest, HumanReviewRequest, HumanReviewResponse, HumanRevokeRequest,
    HumanUnpinRequest, MemoryHistory, MemoryHistoryAnchor, MemoryHistoryOutcome,
    MemoryImportSummary, MemoryListCursor, MemoryListItem, MemoryListState, MemoryProjectFilter,
    MemoryReviewAction, MemoryReviewActionItem, MemoryReviewActor, MemoryVersionProvenance,
    ReviewCursor, ScanReport, SourceErrorBrief,
};
use crate::api::maintenance::{CleanupStepStatus, PurgeCleanupReport, StartupMaintenanceReport};
use crate::api::memory::{
    ApproveOutcome, ArchiveOutcome, ArchiveRequest, BatchDismissOutcome, BootstrapQuery,
    DismissArchiveOutcome, DismissOutcome, EffectiveVersionReviewInfo, EvidenceSummary,
    MemoryRefInput, PendingArchiveProposal, PendingReviewFilter, PendingReviewItem, PinOutcome,
    RememberOutcome, RememberRequest, RememberVersionState, RestoreOutcome, RevokeOutcome,
    SupersedeDecision, SupersedeTargetSnapshot, UnpinOutcome, ValidationFailure,
};
use crate::api::purge::{
    DeletedMemoryNotice, DeletedMemoryReason, PurgeEventPreview, PurgeMemoryPreview, PurgeOutcome,
    PurgePlan, PurgePlanOutcome, PurgePlanPreview, PurgePlanRows, PurgeProjectPreview, PurgeReport,
    PurgeSessionPreview, PurgeTarget, RetainedMemoryNotice, RetainedMemoryReason,
    compute_purge_plan_token,
};
use crate::api::read::{
    EventText, EventWindow, EvidenceBrief, IssueCount, MemoryDetail, MemoryRef, OpenEventsOutcome,
    OpenEventsRequest, ProjectPathAlias, ProjectSummary, StoreStatus, VersionDetail, VersionMeta,
};
use crate::api::rpc::{
    BootstrapProjectSelector, BootstrapResponse, EmptyRequest, ErrorBody, ErrorEnvelope,
    HelloResponse, OpenOutcome, OpenTarget, RPC_VERSION, ReadProjectSelector, ShutdownRequest,
    ShutdownResponse,
};
use crate::api::search::{
    EventHit, EventSessionRef, MemoryHit, RecallHit, RecallHitItem, RecallOutcome, RecallRequest,
    RecallResult,
};
use crate::ids::{EventId, MemoryId, ProjectId, ReviewId, SessionId, VersionId};
use crate::ingest::ProjectAliasKind;
use crate::model::{
    AuthorKind, Category, DomainError, EffectiveBasis, HeadState, Lifecycle, MatchQuality,
    ProjectKind, QuotedSpan, RefKind, Scope, SourceState, Stance, TranscriptRole,
};
use crate::recall::{
    ExcludeSession, RecallInvalidReason, RecallLayer, RecallProjectFilter, RecallTrustTier, Snippet,
};
use crate::trust::{PromotionDenialReason, WriteActor};

fn assert_roundtrip<T>(value: &T)
where
    T: Serialize + DeserializeOwned + PartialEq + Debug,
{
    let json = serde_json::to_string(value).expect("serialize");
    let decoded: T = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(&decoded, value);
}

fn assert_wire_json<T>(value: &T, expected: &Value)
where
    T: Serialize + DeserializeOwned + PartialEq + Debug,
{
    let actual = serde_json::to_value(value).expect("to_value");
    assert_eq!(&actual, expected);
    let decoded: T = serde_json::from_value(expected.clone()).expect("from_value");
    assert_eq!(&decoded, value);
}

fn sample_hash() -> [u8; 32] {
    let mut out = [0u8; 32];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = u8::try_from(i).unwrap_or(0);
    }
    out
}

const SAMPLE_HASH_HEX: &str = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";

fn sample_version_state() -> RememberVersionState {
    RememberVersionState {
        memory_id: MemoryId::from_raw("m-1"),
        version_id: VersionId::from_raw("v-1"),
        is_head: true,
        head_state: HeadState::Proposed,
        is_effective: false,
        effective_version_id: None,
        effective_basis: None,
    }
}

fn sample_supersede_snapshot() -> SupersedeTargetSnapshot {
    SupersedeTargetSnapshot {
        memory_id: MemoryId::from_raw("m-old"),
        head_version_id: VersionId::from_raw("v-old"),
        effective_version_id: Some(VersionId::from_raw("v-old")),
        effective_basis: Some(EffectiveBasis::HumanApproved),
        is_pinned: true,
        superseded_by: None,
    }
}

fn sample_purge_plan() -> PurgePlan {
    let mut plan = PurgePlan {
        plan_token: String::new(),
        sessions_to_delete: 1,
        events_to_delete: 3,
        memories_to_delete: 1,
        projects_to_scrub: 0,
        sessions_to_scrub_text: 1,
        deleted_memories: vec![DeletedMemoryNotice {
            memory_id: MemoryId::from_raw("m-1"),
            reason: DeletedMemoryReason::DirectTarget,
            pinned: false,
        }],
        superseded_to_archive: vec![MemoryId::from_raw("m-2")],
        retained_memories: vec![RetainedMemoryNotice {
            memory_id: MemoryId::from_raw("m-3"),
            reason: RetainedMemoryReason::HumanConfirmedCopy,
        }],
        preview: Box::new(PurgePlanPreview {
            deleted_memories: vec![PurgeMemoryPreview {
                memory_id: MemoryId::from_raw("m-1"),
                title: "Deleted title".to_string(),
            }],
            superseded_memories: vec![PurgeMemoryPreview {
                memory_id: MemoryId::from_raw("m-2"),
                title: "Superseded title".to_string(),
            }],
            retained_memories: vec![PurgeMemoryPreview {
                memory_id: MemoryId::from_raw("m-3"),
                title: "Retained title".to_string(),
            }],
            projects: vec![PurgeProjectPreview {
                project_id: ProjectId::from_raw("p-1"),
                name: "siltbed".to_string(),
            }],
            sessions: vec![PurgeSessionPreview {
                session_id: SessionId::from_raw("s-1"),
                provider: "claude_code".to_string(),
                native_session_id: "ns-1".to_string(),
                time_ms: Some(1_700_000_000_000),
                excerpt: "Session opening".to_string(),
            }],
            events: vec![PurgeEventPreview {
                event_id: EventId::from_raw("e-1"),
                provider: "claude_code".to_string(),
                native_session_id: Some("ns-1".to_string()),
                time_ms: 1_700_000_000_000,
                excerpt: "Event opening".to_string(),
            }],
        }),
    };
    plan.plan_token = compute_purge_plan_token(
        &PurgeTarget::Memory(MemoryId::from_raw("m-1")),
        &plan,
        &PurgePlanRows::default(),
    );
    plan
}

fn sample_agent_context() -> AgentContext {
    AgentContext {
        provider: "claude_code".to_string(),
        native_session_id: Some("sess-1".to_string()),
        t3_thread_id: Some("thread-1".to_string()),
        cwd: Some("/tmp/repo".to_string()),
        git_remote: Some("https://example.invalid/org/repo.git".to_string()),
        git_common_dir: Some("/tmp/repo/.git".to_string()),
        git_branch: Some("main".to_string()),
    }
}

fn sample_memory_hit() -> MemoryHit {
    MemoryHit {
        memory_id: MemoryId::from_raw("m-1"),
        version_id: VersionId::from_raw("v-1"),
        scope: Scope::Project,
        project_id: Some(ProjectId::from_raw("p-1")),
        title: "Always run tests".to_string(),
        category: Category::Preference,
        stance: Stance::Affirmed,
        lifecycle: Lifecycle::Durable,
        trust_tier: RecallTrustTier::HumanApproved,
        head_state: HeadState::Active,
        effective_basis: Some(EffectiveBasis::HumanApproved),
        pinned: true,
        archived: false,
        supersedes_memory_id: None,
        superseded_by: None,
        recorded_at: 1_700_000_000_000,
        snippet: Snippet {
            text: "Always run tests".to_string(),
            char_start: 0,
            char_end: 16,
        },
    }
}

fn sample_event_hit() -> EventHit {
    EventHit {
        event_id: EventId::from_raw("e-1"),
        sessions: vec![EventSessionRef {
            session_id: SessionId::from_raw("s-1"),
            provider: "claude_code".to_string(),
            native_session_id: "native-1".to_string(),
            project_id: Some(ProjectId::from_raw("p-1")),
            ordinal: 2,
        }],
        role: TranscriptRole::User,
        author_kind: AuthorKind::Human,
        occurred_at: Some(1_700_000_000_000),
        recorded_at: 1_700_000_000_001,
        snippet: Snippet {
            text: "hello".to_string(),
            char_start: 0,
            char_end: 5,
        },
    }
}

fn sample_memory_detail() -> MemoryDetail {
    let meta = VersionMeta {
        version_id: VersionId::from_raw("v-1"),
        category: Category::Decision,
        stance: Stance::Affirmed,
        author_kind: AuthorKind::Human,
        recorded_at: 100,
        valid_from: Some(50),
        valid_to: Some(500),
        expires_at: Some(400),
    };
    MemoryDetail {
        memory_id: MemoryId::from_raw("m-1"),
        scope: Scope::Project,
        project_id: Some(ProjectId::from_raw("p-1")),
        lifecycle: Lifecycle::Durable,
        topic_key: Some("storage/wal".to_string()),
        head_version_id: VersionId::from_raw("v-1"),
        head_state: HeadState::Active,
        effective_version_id: Some(VersionId::from_raw("v-1")),
        effective_basis: Some(EffectiveBasis::HumanApproved),
        superseded_by: None,
        pinned_at: Some(200),
        archived_at: None,
        version: VersionDetail {
            meta: meta.clone(),
            content_hash: [7; 32],
            title: "Use WAL".to_string(),
            body: "SQLite runs in WAL mode.".to_string(),
            reason: "Durability".to_string(),
            refs: vec![MemoryRef {
                kind: RefKind::File,
                value: "src/truth.rs".to_string(),
            }],
            evidence: vec![EvidenceBrief {
                ord: 0,
                quote: Some("Always use WAL.".to_string()),
                event_id: Some(EventId::from_raw("e-1")),
                source_state: SourceState::Matched,
            }],
        },
        unverified: false,
        other_versions: vec![meta],
        other_versions_total: 1,
    }
}

#[test]
fn all_wire_structs_roundtrip_and_hash_uses_hex() {
    assert_roundtrip(&MemoryRefInput {
        kind: RefKind::File,
        value: "src/lib.rs".to_string(),
    });
    assert_roundtrip(&RememberRequest {
        actor: WriteActor::Human,
        scope: Scope::Project,
        project_id: Some(ProjectId::from_raw("p-1")),
        origin_project_id: Some(ProjectId::from_raw("p-1")),
        lifecycle: Lifecycle::Durable,
        topic_key: Some("policy/test".to_string()),
        memory_id: None,
        expected_version: None,
        supersedes_memory_id: None,
        supersede_decision: Some(SupersedeDecision::Decline),
        category: Category::Decision,
        stance: Stance::Affirmed,
        title: "Title".to_string(),
        body: "Body".to_string(),
        reason: "Reason".to_string(),
        quote: Some("Quote".to_string()),
        unverified_quote: None,
        refs: vec![MemoryRefInput {
            kind: RefKind::Tag,
            value: "m4".to_string(),
        }],
        provider: Some("claude_code".to_string()),
        native_session_id: Some("s-1".to_string()),
        git_branch: Some("main".to_string()),
        confidence: 0.9,
        valid_from: Some(10),
        valid_to: Some(20),
        expires_at: None,
        idempotency_key: Some("idem-1".to_string()),
        allow_global_policy_override: false,
    });
    assert_roundtrip(&sample_version_state());
    assert_roundtrip(&sample_supersede_snapshot());
    assert_roundtrip(&ArchiveRequest {
        memory_id: MemoryId::from_raw("m-1"),
        actor: WriteActor::Agent,
        expected_version: Some(VersionId::from_raw("v-1")),
        reason: "obsolete".to_string(),
    });
    let evidence_summary = EvidenceSummary {
        ord: 0,
        quote: Some("Always test".to_string()),
        event_id: Some(EventId::from_raw("e-1")),
        source_state: SourceState::Matched,
        span: Some(QuotedSpan::new(0, 11)),
        denial_reasons: vec![PromotionDenialReason::QuoteTooShort],
        gate_version: Some(6),
        checked_at: Some(1234),
    };
    assert_roundtrip(&evidence_summary);
    let archive_prop = PendingArchiveProposal {
        review_id: ReviewId::from_raw("r-1"),
        version_id: VersionId::from_raw("v-1"),
        reason: Some("old".to_string()),
        recorded_at: 500,
    };
    assert_roundtrip(&archive_prop);
    assert_roundtrip(&PendingReviewFilter {
        scope: Some(Scope::Project),
        project_id: Some(ProjectId::from_raw("p-1")),
        provider: Some("claude_code".to_string()),
        native_session_id: Some("ns-1".to_string()),
        background_only: false,
    });
    let default_req_json = serde_json::to_value(HumanReviewRequest::default()).unwrap();
    assert!(
        default_req_json.get("background_only").is_none(),
        "background_only=false must be omitted for wire compatibility with older daemons"
    );
    assert_roundtrip(&HumanReviewRequest {
        background_only: true,
        ..HumanReviewRequest::default()
    });
    let eff_info = EffectiveVersionReviewInfo {
        version_id: VersionId::from_raw("v-0"),
        category: Category::Preference,
        stance: Stance::Rejected,
        title: "Old".to_string(),
        body: "Old body".to_string(),
        reason: "Old reason".to_string(),
        recorded_at: 400,
        valid_from: Some(100),
        valid_to: Some(900),
        expires_at: Some(800),
        content_hash: sample_hash(),
        evidence: vec![evidence_summary.clone()],
    };
    assert_roundtrip(&eff_info);
    assert_eq!(
        serde_json::to_value(&eff_info).unwrap()["content_hash"],
        json!(SAMPLE_HASH_HEX)
    );
    let review_item = PendingReviewItem {
        memory_id: MemoryId::from_raw("m-1"),
        scope: Scope::Project,
        project_id: Some(ProjectId::from_raw("p-1")),
        lifecycle: Lifecycle::Durable,
        topic_key: Some("k".to_string()),
        head_version_id: VersionId::from_raw("v-1"),
        head_state: HeadState::Proposed,
        head_category: Category::Fact,
        head_stance: Stance::Affirmed,
        head_title: "New".to_string(),
        head_body: "New body".to_string(),
        head_reason: "reason".to_string(),
        head_content_hash: sample_hash(),
        head_recorded_at: 600,
        head_valid_from: Some(200),
        head_valid_to: Some(1_000),
        head_expires_at: Some(950),
        head_supersedes_memory_id: None,
        head_provider: Some("claude_code".to_string()),
        head_native_session_id: Some("sess-1".to_string()),
        effective_version_id: Some(VersionId::from_raw("v-0")),
        effective_basis: Some(EffectiveBasis::HumanApproved),
        effective_detail: Some(eff_info),
        pinned_at: None,
        needs_approval: true,
        pending_archive_proposal: Some(archive_prop),
        pending_supersede: Some(sample_supersede_snapshot()),
        head_evidence: vec![evidence_summary],
        effective_evidence_stale: true,
        background: false,
    };
    assert_roundtrip(&review_item);
    let review_json = serde_json::to_value(&review_item).unwrap();
    assert_eq!(review_json["head_content_hash"], json!(SAMPLE_HASH_HEX));
    assert!(
        review_json.get("background").is_none(),
        "background=false must be omitted for wire compatibility"
    );
    let mut bg_review = review_item.clone();
    bg_review.background = true;
    assert_eq!(
        serde_json::to_value(&bg_review).unwrap()["background"],
        json!(true)
    );
    assert_roundtrip(&bg_review);
    assert_roundtrip(&BootstrapQuery {
        project_id: Some(ProjectId::from_raw("p-1")),
    });

    // Search types
    assert_roundtrip(&RecallRequest {
        queries: vec!["wal".to_string()],
        layer: RecallLayer::All,
        projects: RecallProjectFilter::Only(ProjectId::from_raw("p-1")),
        after: Some(1),
        before: Some(2),
        as_of: Some(3),
        include_human_only_states: true,
        exclude_session: Some(ExcludeSession {
            provider: "claude_code".to_string(),
            native_session_id: "s-1".to_string(),
        }),
        limit: 10,
        cursor: Some("rc1.abc".to_string()),
    });
    assert_roundtrip(&RecallResult {
        hits: vec![
            RecallHit {
                item: RecallHitItem::Memory(sample_memory_hit()),
                score: 0.9,
                coverage: 0.8,
            },
            RecallHit {
                item: RecallHitItem::Event(sample_event_hit()),
                score: 0.5,
                coverage: 0.5,
            },
        ],
        match_quality: Some(MatchQuality::Strong),
        next_cursor: Some("rc1.next".to_string()),
        index_lag: 2,
        project_id: Some(ProjectId::from_raw("p-1")),
        semantic: None,
    });
    assert_roundtrip(&RecallResult {
        hits: vec![],
        match_quality: Some(MatchQuality::None),
        next_cursor: None,
        index_lag: 0,
        project_id: None,
        semantic: Some(true),
    });

    // Purge, maintenance, backup types
    let plan = sample_purge_plan();
    assert_roundtrip(&plan);
    assert_eq!(plan.plan_token.len(), 64);
    assert_roundtrip(&PurgeReport {
        sessions_deleted: 1,
        events_deleted: 2,
        memories_deleted: 1,
        projects_scrubbed: 0,
        sessions_text_purged: 1,
        tombstones_written: 4,
        issues_deleted: 0,
        evidence_rows_purged: 1,
        verbatim_memories_revoked: 0,
        deleted_memories: plan.deleted_memories.clone(),
        superseded_archived: plan.superseded_to_archive.clone(),
        retained_memories: plan.retained_memories.clone(),
        commit_seq: Some(42),
        wal_truncated: true,
    });
    let cleanup = PurgeCleanupReport {
        index_caught_up: CleanupStepStatus::Done,
        index_applied_seq: Some(42),
        truth_wal_truncated: CleanupStepStatus::Done,
        index_wal_truncated: CleanupStepStatus::Skipped {
            reason: "nothing_pending",
        },
        vectors_cleaned: CleanupStepStatus::Done,
        new_backup: CleanupStepStatus::Failed { reason: "io_error" },
        new_backup_path: Some(PathBuf::from("/tmp/b.db")),
        old_backups_removed: CleanupStepStatus::Skipped {
            reason: "new_backup_not_created",
        },
        deleted_backups: vec!["store-0000000000001.db".to_string()],
        undeleted_backups: vec![],
        pending_flag_cleared: CleanupStepStatus::Skipped {
            reason: "previous_steps_incomplete",
        },
        quarantine_listed: CleanupStepStatus::Done,
        quarantine_entries: vec![PathBuf::from("/tmp/q")],
        complete: false,
    };
    assert_roundtrip(&cleanup);
    assert_roundtrip(&StartupMaintenanceReport {
        wal_truncated: true,
        temp_files_removed: vec!["tmp.db.tmp".to_string()],
        purge_cleanup_pending: Some(123),
    });
    let backup_info = BackupInfo {
        path: PathBuf::from("/tmp/backups/store-0000000000001.db"),
        file_name: "store-0000000000001.db".to_string(),
        timestamp_ms: 1,
        size_bytes: 4096,
    };
    assert_roundtrip(&backup_info);
    assert_roundtrip(&RotateBackupsReport {
        kept: vec![backup_info],
        deleted: vec!["store-0000000000000.db".to_string()],
    });
    assert_roundtrip(&RestoreReport {
        restored_from: PathBuf::from("/tmp/b.db"),
        quarantined_dir: Some(PathBuf::from("/tmp/q/store-1")),
        store_id: "store-id".to_string(),
        previous_epoch: Some(1),
        backup_epoch: 1,
        new_epoch: 2,
        index_files_removed: vec!["index.db".to_string()],
        purge_cleanup_pending: None,
        disabled_sources: Vec::new(),
    });

    // Read types
    assert_roundtrip(&sample_memory_detail());
    assert_roundtrip(&OpenEventsRequest {
        event_id: EventId::from_raw("e-1"),
        session_id: Some(SessionId::from_raw("s-1")),
        before: 5,
        after: 5,
        text_from: 0,
    });
    let store_status = StoreStatus {
        sources: 2,
        sessions: 3,
        events: 10,
        active_memories: 4,
        pending_reviews: 1,
        issues: vec![IssueCount {
            code: "redaction_failed".to_string(),
            count: 1,
        }],
        latest_seq: 15,
        verified_seq: 14,
        purge_cleanup_pending: false,
    };
    assert_roundtrip(&store_status);
    let project_summary = ProjectSummary {
        project_id: ProjectId::from_raw("p-1"),
        name: "siltbed".to_string(),
        kind: ProjectKind::Repo,
        merged_into: None,
        path_aliases: vec![ProjectPathAlias {
            kind: ProjectAliasKind::Cwd,
            path: "/tmp/repo".to_string(),
        }],
    };
    assert_roundtrip(&project_summary);

    // RPC & Agent & Human request/response types
    assert_roundtrip(&HelloResponse {
        service: "siltbed-memoryd".to_string(),
        version: "0.1.0".to_string(),
        rpc_version: RPC_VERSION,
        store_schema_version: 1,
        sqlite_version: "3.51.3".to_string(),
        pid: 42,
    });
    assert_roundtrip(&ShutdownRequest {
        client_rpc_version: 2,
    });
    assert_roundtrip(&ShutdownResponse { accepted: true });
    assert_roundtrip(&EmptyRequest {});
    assert_roundtrip(&ErrorEnvelope {
        error: ErrorBody {
            code: "store_corrupt".to_string(),
            message: "store database is corrupt".to_string(),
        },
    });
    assert_roundtrip(&BootstrapResponse {
        text: "<siltbed_memory>\n</siltbed_memory>".to_string(),
        project_id: Some(ProjectId::from_raw("p-1")),
        estimated_tokens: 12,
    });

    let ctx = sample_agent_context();
    assert_roundtrip(&ctx);
    assert_roundtrip(&AgentBootstrapRequest {
        context: ctx.clone(),
        project: BootstrapProjectSelector::Current,
        token_budget: Some(800),
    });
    assert_roundtrip(&AgentRecallRequest {
        context: ctx.clone(),
        queries: vec!["wal".to_string()],
        layer: RecallLayer::All,
        project: ReadProjectSelector::All,
        after: None,
        before: None,
        as_of: None,
        include_current_session: false,
        limit: 20,
        cursor: None,
        caller: None,
    });
    assert_roundtrip(&AgentRecallRequest {
        context: ctx.clone(),
        queries: vec!["wal".to_string()],
        layer: RecallLayer::All,
        project: ReadProjectSelector::Current,
        after: None,
        before: None,
        as_of: None,
        include_current_session: false,
        limit: 20,
        cursor: None,
        caller: Some(crate::api::CallerIdentity {
            cwd: Some("/work/real".to_string()),
            git_remote: Some("git@github.com:org/repo.git".to_string()),
            git_common_dir: Some("/work/real/.git".to_string()),
        }),
    });
    let plain_recall = RecallRequest {
        queries: vec!["wal".to_string()],
        ..RecallRequest::default()
    };
    let plain_json = serde_json::to_string(&plain_recall).unwrap();
    let decoded_human: crate::api::HumanRecallRequest = serde_json::from_str(&plain_json).unwrap();
    assert_eq!(decoded_human.caller, None);
    assert_eq!(decoded_human.queries, vec!["wal".to_string()]);
    assert_roundtrip(&crate::api::HumanRecallRequest::from_recall(
        plain_recall,
        Some(crate::api::CallerIdentity {
            cwd: Some("/work/cli".to_string()),
            git_remote: None,
            git_common_dir: None,
        }),
    ));
    assert_roundtrip(&AgentOpenRequest {
        context: ctx.clone(),
        target: OpenTarget::Memory {
            memory_id: MemoryId::from_raw("m-1"),
            version_id: None,
        },
    });
    assert_roundtrip(&AgentRememberRequest {
        context: ctx.clone(),
        scope: Scope::Project,
        project: BootstrapProjectSelector::Current,
        lifecycle: Lifecycle::Durable,
        topic_key: Some("k".to_string()),
        memory_id: None,
        expected_version: None,
        supersedes_memory_id: None,
        category: Category::Decision,
        stance: Stance::Affirmed,
        title: "t".to_string(),
        body: "b".to_string(),
        reason: "r".to_string(),
        quote: None,
        refs: vec![],
        confidence: 0.8,
        valid_from: None,
        valid_to: None,
        expires_at: None,
        idempotency_key: Some("id-1".to_string()),
    });
    assert_roundtrip(&AgentArchiveRequest {
        context: ctx,
        memory_id: MemoryId::from_raw("m-1"),
        expected_version: Some(VersionId::from_raw("v-1")),
        reason: "done".to_string(),
    });

    let review_cursor = ReviewCursor {
        head_recorded_at: 1_000,
        memory_id: MemoryId::from_raw("m-1"),
    };
    assert_roundtrip(&HumanReviewRequest {
        memory_id: Some(MemoryId::from_raw("m-1")),
        cursor: Some(review_cursor.clone()),
        ..HumanReviewRequest::default()
    });
    assert_roundtrip(&HumanReviewResponse {
        items: vec![review_item],
        total: 2,
        next_cursor: Some(review_cursor),
    });
    let approve_req = HumanApproveRequest {
        memory_id: MemoryId::from_raw("m-1"),
        version_id: VersionId::from_raw("v-1"),
        content_hash: sample_hash(),
        supersede_decision: Some(SupersedeDecision::Apply {
            expected_target_effective_version: Some(VersionId::from_raw("v-0")),
        }),
        reason: Some("looks good".to_string()),
        expected_state: None,
    };
    assert_roundtrip(&approve_req);
    assert!(
        serde_json::to_value(&approve_req)
            .unwrap()
            .get("expected_state")
            .is_none(),
        "expected_state=None must not be serialized"
    );
    assert_eq!(
        serde_json::to_value(&approve_req).unwrap()["content_hash"],
        json!(SAMPLE_HASH_HEX)
    );
    assert_roundtrip(&HumanDismissRequest {
        memory_id: MemoryId::from_raw("m-1"),
        version_id: VersionId::from_raw("v-1"),
        reason: None,
        expected_state: None,
    });
    assert_roundtrip(&HumanDismissSessionRequest {
        provider: "claude_code".to_string(),
        native_session_id: "s-1".to_string(),
        reason: Some("spam".to_string()),
    });
    assert_roundtrip(&HumanRevokeRequest {
        memory_id: MemoryId::from_raw("m-1"),
        reason: None,
        expected_state: None,
    });
    assert_roundtrip(&HumanArchiveRequest {
        memory_id: MemoryId::from_raw("m-1"),
        expected_version: None,
        reason: "done".to_string(),
        expected_state: None,
    });
    assert_roundtrip(&HumanRestoreRequest {
        memory_id: MemoryId::from_raw("m-1"),
        reason: None,
        expected_state: None,
    });
    assert_roundtrip(&HumanPinRequest {
        memory_id: MemoryId::from_raw("m-1"),
        reason: None,
        expected_state: None,
    });
    assert_roundtrip(&HumanUnpinRequest {
        memory_id: MemoryId::from_raw("m-1"),
        reason: None,
        expected_state: None,
    });
    assert_roundtrip(&HumanDismissArchiveRequest {
        memory_id: MemoryId::from_raw("m-1"),
        reason: None,
        expected_state: None,
    });
    assert_roundtrip(&HumanOpenRequest {
        target: OpenTarget::Events {
            event_id: EventId::from_raw("e-1"),
            session_id: None,
            before: 3,
            after: 3,
            text_from: 0,
        },
        include_human_only_states: true,
    });
    assert_roundtrip(&HumanBootstrapRequest {
        project_id: Some(ProjectId::from_raw("p-1")),
        token_budget: Some(1200),
    });
    assert_roundtrip(&HumanPurgePlanRequest {
        target: PurgeTarget::Memory(MemoryId::from_raw("m-1")),
    });
    assert_roundtrip(&HumanPurgePlanResponse {
        outcome: PurgePlanOutcome::Planned(plan.clone()),
        events_sharing_text: Some(2),
        token_binds_project_names: true,
    });
    // Older daemon payloads omitting `token_binds_project_names` must default to `false`.
    let legacy_plan_resp: HumanPurgePlanResponse =
        serde_json::from_str(r#"{"outcome":{"outcome":"not_found"},"events_sharing_text":null}"#)
            .expect("deserialize legacy purge plan response");
    assert!(!legacy_plan_resp.token_binds_project_names);
    assert_roundtrip(&HumanPurgeRequest {
        target: PurgeTarget::Memory(MemoryId::from_raw("m-1")),
        plan_token: plan.plan_token.clone(),
    });
    assert_roundtrip(&HumanPurgeResponse {
        outcome: PurgeOutcome::PlanChanged(plan),
        cleanup: Some(cleanup),
    });
    assert_roundtrip(&PurgeCleanupReport::preflight_check_failed());
    let err_brief = SourceErrorBrief {
        provider: "codex".to_string(),
        error_code: "io_error".to_string(),
        backoff_until_ms: Some(9_000),
    };
    let embedding_status = EmbeddingStatus {
        state: EmbeddingState::Paused {
            reason: "model_missing".to_string(),
            retry_at_ms: Some(120_000),
        },
        model: Some("multilingual-e5-small".to_string()),
        dimensions: Some(384),
        vectors_stored: 12,
        entities_stored: 5,
        pending_memories: 2,
        pending_events: 7,
        skipped_entities: 1,
        file_bytes: 8_192,
        query_state: Some(EmbeddingQueryState::Paused {
            reason: "runtime_error".to_string(),
            retry_at_ms: Some(180_000),
        }),
        remote: None,
        reload_applied: None,
    };
    assert_roundtrip(&EmbeddingStatus::off());
    assert_roundtrip(&EmbeddingStatus::config_invalid("unknown_model"));
    // `reload_applied: None` must be omitted from JSON, and older daemon JSON without
    // `reload_applied` must deserialize cleanly to `None`; `Some(true)` and `Some(false)` must
    // roundtrip cleanly on both `EmbeddingStatus` and `ReflectStatus` (§11.2).
    let off_emb_json = serde_json::to_string(&EmbeddingStatus::off()).unwrap();
    assert!(!off_emb_json.contains("reload_applied"));
    assert_eq!(
        serde_json::from_str::<EmbeddingStatus>(&off_emb_json).unwrap(),
        EmbeddingStatus::off()
    );
    let mut emb_applied = EmbeddingStatus::off();
    emb_applied.reload_applied = Some(true);
    assert_roundtrip(&emb_applied);
    let mut emb_timeout = EmbeddingStatus::off();
    emb_timeout.reload_applied = Some(false);
    assert_roundtrip(&emb_timeout);

    let off_ref_json = serde_json::to_string(&crate::api::human::ReflectStatus::off(0)).unwrap();
    assert!(!off_ref_json.contains("reload_applied"));
    assert_eq!(
        serde_json::from_str::<crate::api::human::ReflectStatus>(&off_ref_json).unwrap(),
        crate::api::human::ReflectStatus::off(0)
    );
    let mut ref_applied = crate::api::human::ReflectStatus::off(0);
    ref_applied.reload_applied = Some(true);
    assert_roundtrip(&ref_applied);
    let mut ref_timeout = crate::api::human::ReflectStatus::off(0);
    ref_timeout.reload_applied = Some(false);
    assert_roundtrip(&ref_timeout);
    assert_roundtrip(&EmbeddingStatus {
        state: EmbeddingState::AwaitingConsent,
        query_state: None,
        remote: Some(EmbeddingRemoteStatus {
            host: "api.example.com".to_string(),
            spec_id: Some("a".repeat(64)),
            consented: false,
            allowed_projects: 0,
            include_events: false,
            withheld_unapproved: 3,
            withheld_secret: 1,
            requests_sent: 0,
            chars_sent: 0,
        }),
        ..embedding_status.clone()
    });
    // `spec_id: None` must be omitted from JSON, and older daemon JSON without `spec_id` must
    // deserialize cleanly to `None` (§17.3).
    let remote_no_spec = EmbeddingRemoteStatus {
        host: "api.example.com".to_string(),
        spec_id: None,
        consented: true,
        allowed_projects: 1,
        include_events: false,
        withheld_unapproved: 0,
        withheld_secret: 0,
        requests_sent: 2,
        chars_sent: 100,
    };
    let remote_no_spec_json = serde_json::to_string(&remote_no_spec).unwrap();
    assert!(
        !remote_no_spec_json.contains("spec_id"),
        "None spec_id must be omitted from JSON: {remote_no_spec_json}"
    );
    let parsed_old_remote: EmbeddingRemoteStatus =
        serde_json::from_str(&remote_no_spec_json).unwrap();
    assert_eq!(parsed_old_remote, remote_no_spec);
    let consent = EmbeddingConsent {
        spec_id: "a".repeat(64),
        endpoint: "https://api.example.com/v1".to_string(),
        model: "embed-v1".to_string(),
        include_events: false,
        revision: 2,
        granted_at: 1_700_000_000_000,
        allowed_projects: vec![ProjectId::from_raw("proj-1")],
    };
    assert_roundtrip(&consent);
    assert_roundtrip(&EmbeddingConsentState {
        active: Some(consent.clone()),
        revision: 2,
    });
    assert_roundtrip(&HumanEmbeddingConsentRequest {
        project_ids: Some(vec![ProjectId::from_raw("proj-1")]),
        cwd: None,
        git_remote: None,
        git_common_dir: None,
        include_events: true,
    });
    assert_roundtrip(&HumanEmbeddingConsentResponse {
        consent: Some(consent),
        revision: 2,
        resolved_projects: vec![project_summary.clone()],
        stats: EgressScopeStats {
            memories: 5,
            memory_chars: 420,
            events: 0,
            event_chars: 0,
            withheld_unapproved: 2,
            withheld_secret: 1,
        },
    });
    assert_roundtrip(&HumanEmbeddingConsentSetRequest {
        spec_id: "a".repeat(64),
        endpoint: "https://api.example.com/v1".to_string(),
        model: "embed-v1".to_string(),
        project_ids: vec![ProjectId::from_raw("proj-1")],
        include_events: false,
        expected_revision: Some(3),
    });
    assert_roundtrip(&HumanEmbeddingConsentSetRequest {
        spec_id: "a".repeat(64),
        endpoint: "https://api.example.com/v1".to_string(),
        model: "embed-v1".to_string(),
        project_ids: vec![ProjectId::from_raw("proj-1")],
        include_events: true,
        expected_revision: None,
    });
    assert_roundtrip(&crate::api::human::HumanReflectConsentSetRequest {
        sources: vec![crate::api::human::HumanReflectConsentSetSource {
            provider: crate::model::SourceProvider::Codex,
            engine_id: "b".repeat(64),
        }],
        project_ids: vec![ProjectId::from_raw("proj-1")],
        include_backlog: false,
        expected_revision: 2,
    });
    // `expected_revision` is required on `HumanReflectConsentSetRequest` (§11.2).
    assert!(
        serde_json::from_str::<crate::api::human::HumanReflectConsentSetRequest>(
            r#"{"sources":[],"project_ids":[],"include_backlog":false}"#
        )
        .is_err()
    );
    assert_roundtrip(&EmbeddingStatus {
        state: EmbeddingState::Idle,
        query_state: Some(EmbeddingQueryState::Ready),
        ..embedding_status.clone()
    });
    assert_roundtrip(&EmbeddingStatus {
        state: EmbeddingState::Computing,
        query_state: Some(EmbeddingQueryState::Uncalibrated),
        ..embedding_status.clone()
    });
    assert_roundtrip(&EmbeddingStatus {
        state: EmbeddingState::Waiting,
        query_state: None,
        ..embedding_status.clone()
    });
    assert_roundtrip(&embedding_status);
    assert_roundtrip(&DaemonStatus {
        version: "0.1.0".to_string(),
        rpc_version: RPC_VERSION,
        pid: 100,
        store: store_status,
        index_ready: true,
        index_applied_seq: Some(15),
        index_lag: Some(0),
        writes_halted_reason: None,
        source_errors: vec![err_brief.clone()],
        projects: vec![project_summary],
        memory_imports: MemoryImportSummary::default(),
        access_policy: Some(AccessPolicy::default_full()),
        embedding: Some(embedding_status),
    });
    assert_roundtrip(&AgentAccessResponse {
        agent_mode: crate::model::AgentAccessMode::WriteOnly,
    });
    assert_roundtrip(&AccessPolicy {
        agent_mode: crate::model::AgentAccessMode::HumanOnly,
        require_terminal: true,
        updated_at: 12_345,
    });
    assert_roundtrip(&HumanAccessSetRequest {
        agent_mode: Some(crate::model::AgentAccessMode::WriteOnly),
        require_terminal: Some(true),
    });
    assert_roundtrip(&HumanBackupRequest {
        rotate_keep: Some(7),
    });
    assert_roundtrip(&HumanBackupResponse {
        outcome: BackupOutcome::SourceCorrupt,
        rotated: None,
    });
    assert_roundtrip(&ScanReport {
        sources_scanned: 3,
        batches_ingested: 4,
        attributions_updated: 1,
        verifications_run: 2,
        source_errors: vec![err_brief],
        memory_imports: MemoryImportSummary::default(),
    });

    // Older daemons omitting `memory_imports` must still deserialize cleanly (`RPC_VERSION` unchanged).
    let old_scan: ScanReport = serde_json::from_value(json!({
        "sources_scanned": 1,
        "batches_ingested": 2,
        "attributions_updated": 0,
        "verifications_run": 1,
        "source_errors": []
    }))
    .unwrap();
    assert_eq!(old_scan.memory_imports, MemoryImportSummary::default());

    // Older daemons omitting `access_policy` in `DaemonStatus` deserialize it as `None`
    // rather than misreporting `human-only`.
    let old_status: DaemonStatus = serde_json::from_value(json!({
        "version": "0.1.0",
        "rpc_version": RPC_VERSION,
        "pid": 100,
        "store": {
            "sources": 0,
            "sessions": 0,
            "events": 0,
            "active_memories": 0,
            "pending_reviews": 0,
            "issues": [],
            "latest_seq": 0,
            "verified_seq": 0,
            "purge_cleanup_pending": false
        },
        "index_ready": true,
        "index_applied_seq": 0,
        "index_lag": 0,
        "writes_halted_reason": null,
        "source_errors": [],
        "projects": []
    }))
    .unwrap();
    assert_eq!(old_status.access_policy, None);
}

#[test]
fn pinned_json_samples_for_every_wire_enum() {
    assert_wire_json(
        &ValidationFailure::Domain(DomainError::ContainsNul { field: "title" }),
        &json!({
            "outcome": "domain",
            "detail": {
                "outcome": "contains_nul",
                "detail": { "field": "title" }
            }
        }),
    );
    assert_wire_json(
        &ValidationFailure::ProjectNotFound,
        &json!({ "outcome": "project_not_found" }),
    );
    assert_wire_json(
        &RememberOutcome::TopicConflict {
            memory_id: MemoryId::from_raw("m-1"),
            head_version_id: VersionId::from_raw("v-1"),
        },
        &json!({
            "outcome": "topic_conflict",
            "detail": { "memory_id": "m-1", "head_version_id": "v-1" }
        }),
    );
    assert_wire_json(
        &RememberOutcome::IdempotencyMismatch,
        &json!({ "outcome": "idempotency_mismatch" }),
    );
    assert_wire_json(
        &RememberOutcome::Submitted,
        &json!({ "outcome": "submitted" }),
    );
    assert_wire_json(
        &SupersedeDecision::Apply {
            expected_target_effective_version: Some(VersionId::from_raw("v-0")),
        },
        &json!({
            "outcome": "apply",
            "detail": { "expected_target_effective_version": "v-0" }
        }),
    );
    assert_wire_json(
        &SupersedeDecision::Decline,
        &json!({ "outcome": "decline" }),
    );
    assert_wire_json(
        &ApproveOutcome::Approved {
            memory_id: MemoryId::from_raw("m-1"),
            version_id: VersionId::from_raw("v-1"),
            superseded_memory_id: None,
            supersede_declined: false,
            commit_seq: 7,
        },
        &json!({
            "outcome": "approved",
            "detail": {
                "memory_id": "m-1",
                "version_id": "v-1",
                "superseded_memory_id": null,
                "supersede_declined": false,
                "commit_seq": 7
            }
        }),
    );
    assert_wire_json(
        &DismissOutcome::NotProposed {
            head_state: HeadState::Active,
        },
        &json!({
            "outcome": "not_proposed",
            "detail": { "head_state": "active" }
        }),
    );
    assert_wire_json(
        &BatchDismissOutcome::Completed {
            dismissed_count: 1,
            memory_ids: vec![MemoryId::from_raw("m-1")],
            superseded_memories: vec![],
            commit_seq: Some(8),
        },
        &json!({
            "outcome": "completed",
            "detail": {
                "dismissed_count": 1,
                "memory_ids": ["m-1"],
                "superseded_memories": [],
                "commit_seq": 8
            }
        }),
    );
    assert_wire_json(
        &RevokeOutcome::NoEffectiveVersion,
        &json!({ "outcome": "no_effective_version" }),
    );
    assert_wire_json(
        &ArchiveOutcome::ProposedArchive {
            memory_id: MemoryId::from_raw("m-1"),
            version_id: VersionId::from_raw("v-1"),
            commit_seq: 9,
        },
        &json!({
            "outcome": "proposed_archive",
            "detail": { "memory_id": "m-1", "version_id": "v-1", "commit_seq": 9 }
        }),
    );
    assert_wire_json(
        &RestoreOutcome::Restored {
            memory_id: MemoryId::from_raw("m-1"),
            commit_seq: 10,
        },
        &json!({
            "outcome": "restored",
            "detail": { "memory_id": "m-1", "commit_seq": 10 }
        }),
    );
    assert_wire_json(
        &PinOutcome::AlreadyPinned,
        &json!({ "outcome": "already_pinned" }),
    );
    assert_wire_json(
        &UnpinOutcome::NotPinned,
        &json!({ "outcome": "not_pinned" }),
    );
    assert_wire_json(
        &DismissArchiveOutcome::NoPendingArchiveProposal,
        &json!({ "outcome": "no_pending_archive_proposal" }),
    );
    assert_wire_json(
        &RecallOutcome::InvalidRequest(RecallInvalidReason::TooManyQueries),
        &json!({
            "outcome": "invalid_request",
            "detail": "too_many_queries"
        }),
    );
    assert_wire_json(
        &RecallHitItem::Event(sample_event_hit()),
        &json!({
            "outcome": "event",
            "detail": {
                "event_id": "e-1",
                "sessions": [{
                    "session_id": "s-1",
                    "provider": "claude_code",
                    "native_session_id": "native-1",
                    "project_id": "p-1",
                    "ordinal": 2
                }],
                "role": "user",
                "author_kind": "human",
                "occurred_at": 1_700_000_000_000i64,
                "recorded_at": 1_700_000_000_001i64,
                "snippet": { "text": "hello", "char_start": 0, "char_end": 5 }
            }
        }),
    );
    assert_wire_json(
        &PurgeTarget::Project(ProjectId::from_raw("p-1")),
        &json!({ "outcome": "project", "detail": "p-1" }),
    );
    assert_wire_json(
        &DeletedMemoryReason::EventEvidenceBound,
        &json!("event_evidence_bound"),
    );
    assert_wire_json(
        &RetainedMemoryReason::GlobalOriginProjectPurged,
        &json!("global_origin_project_purged"),
    );
    assert_wire_json(
        &PurgePlanOutcome::NotFound,
        &json!({ "outcome": "not_found" }),
    );
    assert_wire_json(&PurgeOutcome::NotFound, &json!({ "outcome": "not_found" }));
    assert_wire_json(
        &CleanupStepStatus::Failed {
            reason: "wal_checkpoint_busy",
        },
        &json!({
            "outcome": "failed",
            "detail": { "reason": "wal_checkpoint_busy" }
        }),
    );
    assert_wire_json(
        &BackupOutcome::SourceCorrupt,
        &json!({ "outcome": "source_corrupt" }),
    );
    assert_wire_json(
        &ReadProjectSelector::Id(ProjectId::from_raw("p-1")),
        &json!({ "outcome": "id", "detail": "p-1" }),
    );
    assert_wire_json(
        &BootstrapProjectSelector::Global,
        &json!({ "outcome": "global" }),
    );
    assert_wire_json(
        &OpenTarget::Memory {
            memory_id: MemoryId::from_raw("m-1"),
            version_id: Some(VersionId::from_raw("v-2")),
        },
        &json!({
            "outcome": "memory",
            "detail": { "memory_id": "m-1", "version_id": "v-2" }
        }),
    );
    assert_wire_json(
        &OpenOutcome::MemoryNotFound,
        &json!({ "outcome": "memory_not_found" }),
    );
    assert_wire_json(
        &OpenOutcome::VersionDismissed,
        &json!({ "outcome": "version_dismissed" }),
    );
    assert_wire_json(
        &OpenEventsOutcome::Found(Box::new(EventWindow {
            session_id: SessionId::from_raw("s-1"),
            provider: "claude_code".to_string(),
            native_session_id: "ns-1".to_string(),
            project_id: None,
            before: vec![],
            event: EventText {
                event_id: EventId::from_raw("e-1"),
                ordinal: 0,
                role: TranscriptRole::User,
                author_kind: AuthorKind::Human,
                occurred_at: Some(10),
                text: "hi".to_string(),
                text_from: 0,
                total_chars: 2,
            },
            after: vec![],
        })),
        &json!({
            "outcome": "found",
            "detail": {
                "session_id": "s-1",
                "provider": "claude_code",
                "native_session_id": "ns-1",
                "project_id": null,
                "before": [],
                "event": {
                    "event_id": "e-1",
                    "ordinal": 0,
                    "role": "user",
                    "author_kind": "human",
                    "occurred_at": 10,
                    "text": "hi",
                    "text_from": 0,
                    "total_chars": 2
                },
                "after": []
            }
        }),
    );
}

#[test]
fn agent_requests_reject_privileged_and_unknown_fields() {
    let bad_ctx = json!({
        "provider": "claude_code",
        "actor": "human"
    });
    assert!(serde_json::from_value::<AgentContext>(bad_ctx).is_err());

    let bad_bootstrap = json!({
        "context": { "provider": "claude_code" },
        "include_human_only_states": true
    });
    assert!(serde_json::from_value::<AgentBootstrapRequest>(bad_bootstrap).is_err());

    let bad_recall = json!({
        "context": { "provider": "claude_code" },
        "include_human_only_states": true
    });
    assert!(serde_json::from_value::<AgentRecallRequest>(bad_recall).is_err());

    let bad_open = json!({
        "context": { "provider": "claude_code" },
        "target": {
            "outcome": "memory",
            "detail": { "memory_id": "m-1" }
        },
        "dismissed": true
    });
    assert!(serde_json::from_value::<AgentOpenRequest>(bad_open).is_err());

    let bad_remember_actor = json!({
        "context": { "provider": "claude_code" },
        "scope": "global",
        "category": "fact",
        "title": "t",
        "body": "b",
        "reason": "r",
        "actor": "human"
    });
    assert!(serde_json::from_value::<AgentRememberRequest>(bad_remember_actor).is_err());

    let bad_remember_override = json!({
        "context": { "provider": "claude_code" },
        "scope": "global",
        "category": "fact",
        "title": "t",
        "body": "b",
        "reason": "r",
        "allow_global_policy_override": true
    });
    assert!(serde_json::from_value::<AgentRememberRequest>(bad_remember_override).is_err());

    let bad_archive = json!({
        "context": { "provider": "claude_code" },
        "memory_id": "m-1",
        "reason": "r",
        "actor": "human"
    });
    assert!(serde_json::from_value::<AgentArchiveRequest>(bad_archive).is_err());
}

#[test]
fn purge_plan_token_binds_target_and_every_plan_field() {
    let target_a = PurgeTarget::Memory(MemoryId::from_raw("m-1"));
    let target_b = PurgeTarget::Memory(MemoryId::from_raw("m-2"));
    let plan = sample_purge_plan();
    let v1 = vec!["v-1".to_string()];
    let v1_v2 = vec!["v-1".to_string(), "v-2".to_string()];
    let rows_v1 = PurgePlanRows {
        deleted_memory_version_ids: &v1,
        ..PurgePlanRows::default()
    };
    let rows_v2 = PurgePlanRows {
        deleted_memory_version_ids: &v1_v2,
        ..PurgePlanRows::default()
    };

    let tok_a = compute_purge_plan_token(&target_a, &plan, &rows_v1);
    let tok_b = compute_purge_plan_token(&target_b, &plan, &rows_v1);
    assert_eq!(tok_a.len(), 64);
    assert_ne!(tok_a, tok_b);
    assert_ne!(tok_a, compute_purge_plan_token(&target_a, &plan, &rows_v2));

    let mut changed = plan.clone();
    changed.events_to_delete += 1;
    assert_ne!(
        tok_a,
        compute_purge_plan_token(&target_a, &changed, &rows_v1)
    );
}

#[test]
fn a_reason_unknown_to_the_client_does_not_hide_the_rest_of_the_response() {
    let step: CleanupStepStatus =
        serde_json::from_str(r#"{"outcome":"failed","detail":{"reason":"added_later"}}"#).unwrap();
    assert_eq!(step, CleanupStepStatus::Failed { reason: "unknown" });
}

#[test]
fn purge_cleanup_report_defaults_missing_vectors_cleaned_to_not_reported() {
    let raw = serde_json::json!({
        "index_caught_up": {"outcome": "done"},
        "index_applied_seq": 1,
        "truth_wal_truncated": {"outcome": "done"},
        "index_wal_truncated": {"outcome": "done"},
        "new_backup": {"outcome": "done"},
        "new_backup_path": null,
        "old_backups_removed": {"outcome": "done"},
        "deleted_backups": [],
        "undeleted_backups": [],
        "pending_flag_cleared": {"outcome": "done"},
        "quarantine_listed": {"outcome": "done"},
        "quarantine_entries": [],
        "complete": true
    });
    let parsed: PurgeCleanupReport = serde_json::from_value(raw).unwrap();
    assert_eq!(
        parsed.vectors_cleaned,
        CleanupStepStatus::Skipped {
            reason: "not_reported"
        }
    );
    let roundtrip: PurgeCleanupReport =
        serde_json::from_str(&serde_json::to_string(&parsed).unwrap()).unwrap();
    assert_eq!(roundtrip, parsed);
}

#[test]
fn recall_result_and_embedding_status_preserve_wire_backward_compatibility() {
    let kw_only = RecallResult {
        hits: Vec::new(),
        match_quality: Some(MatchQuality::None),
        next_cursor: None,
        index_lag: 0,
        project_id: None,
        semantic: None,
    };
    let kw_json = serde_json::to_value(&kw_only).unwrap();
    assert!(
        kw_json.get("semantic").is_none(),
        "semantic=None must be omitted from JSON: {kw_json}"
    );

    // Pre-B3s3 payload without `semantic` deserializes cleanly as `None`.
    let legacy_recall = serde_json::json!({
        "hits": [],
        "match_quality": "none",
        "next_cursor": null,
        "index_lag": 0,
        "project_id": null
    });
    let parsed_recall: RecallResult = serde_json::from_value(legacy_recall).unwrap();
    assert_eq!(parsed_recall.semantic, None);

    // `EmbeddingStatus::off()` omits `query_state` and `remote`, and legacy JSON without them still parses.
    let off_json = serde_json::to_value(EmbeddingStatus::off()).unwrap();
    assert!(off_json.get("query_state").is_none());
    assert!(off_json.get("remote").is_none());
    let legacy_emb = serde_json::json!({
        "state": {"state": "idle"},
        "model": "multilingual-e5-small",
        "dimensions": 384,
        "vectors_stored": 10,
        "entities_stored": 5,
        "pending_memories": 0,
        "pending_events": 0,
        "skipped_entities": 0,
        "file_bytes": 4096
    });
    let parsed_emb: EmbeddingStatus = serde_json::from_value(legacy_emb).unwrap();
    assert_eq!(parsed_emb.query_state, None);
    assert_eq!(parsed_emb.remote, None);
}

#[test]
fn d1_human_api_types_roundtrip_reject_unknown_fields_and_preserve_review_compat() {
    let mem_cursor = MemoryListCursor {
        recorded_at: 1_700_000_000_000,
        memory_id: MemoryId::from_raw("m-1"),
    };
    let mem_req = HumanMemoriesRequest {
        state: MemoryListState::Effective,
        project: MemoryProjectFilter::Id(ProjectId::from_raw("p-1")),
        limit: Some(50),
        cursor: Some(mem_cursor.clone()),
    };
    assert_roundtrip(&mem_req);
    assert_roundtrip(&HumanMemoriesRequest {
        state: MemoryListState::Proposed,
        project: MemoryProjectFilter::Global,
        limit: None,
        cursor: None,
    });
    assert_roundtrip(&HumanMemoriesResponse {
        items: vec![MemoryListItem {
            memory_id: MemoryId::from_raw("m-1"),
            version_id: VersionId::from_raw("v-1"),
            scope: Scope::Project,
            project_id: Some(ProjectId::from_raw("p-1")),
            lifecycle: Lifecycle::Durable,
            topic_key: Some("k".to_string()),
            category: Category::Decision,
            stance: Stance::Affirmed,
            title: "Use WAL".to_string(),
            body_excerpt: "SQLite runs in WAL mode.".to_string(),
            body_chars: 24,
            head_state: HeadState::Active,
            effective_basis: Some(EffectiveBasis::HumanApproved),
            has_pending_update: false,
            pinned: true,
            archived_at: None,
            superseded_by: None,
            valid_from: Some(10),
            valid_to: Some(20),
            expires_at: Some(30),
            active_now: true,
            recorded_at: 1_700_000_000_000,
            approved_at: Some(1_700_000_000_500),
            provider: Some("claude_code".to_string()),
            background: false,
        }],
        total: 1,
        next_cursor: Some(mem_cursor),
    });
    let mem_item_json = serde_json::to_value(&MemoryListItem {
        memory_id: MemoryId::from_raw("m-1"),
        version_id: VersionId::from_raw("v-1"),
        scope: Scope::Project,
        project_id: Some(ProjectId::from_raw("p-1")),
        lifecycle: Lifecycle::Durable,
        topic_key: None,
        category: Category::Decision,
        stance: Stance::Affirmed,
        title: "Use WAL".to_string(),
        body_excerpt: "SQLite runs in WAL mode.".to_string(),
        body_chars: 24,
        head_state: HeadState::Proposed,
        effective_basis: None,
        has_pending_update: false,
        pinned: false,
        archived_at: None,
        superseded_by: None,
        valid_from: None,
        valid_to: None,
        expires_at: None,
        active_now: true,
        recorded_at: 1_700_000_000_000,
        approved_at: None,
        provider: Some("claude_code".to_string()),
        background: false,
    })
    .unwrap();
    assert!(mem_item_json.get("background").is_none());
    let mut mem_item_bg: MemoryListItem = serde_json::from_value(mem_item_json).unwrap();
    assert!(!mem_item_bg.background);
    mem_item_bg.background = true;
    assert_eq!(
        serde_json::to_value(&mem_item_bg).unwrap()["background"],
        json!(true)
    );
    assert_roundtrip(&mem_item_bg);

    assert_roundtrip(&HumanMemoryHistoryRequest {
        memory_id: MemoryId::from_raw("m-1"),
        version_id: None,
    });
    assert_roundtrip(&MemoryHistoryOutcome::NotFound);
    assert_roundtrip(&MemoryHistoryOutcome::Found(MemoryHistory {
        memory_id: MemoryId::from_raw("m-1"),
        head_version_id: VersionId::from_raw("v-2"),
        versions: vec![MemoryVersionProvenance {
            version_id: VersionId::from_raw("v-2"),
            author_kind: AuthorKind::Agent,
            provider: Some("codex".to_string()),
            native_session_id: Some("ns-1".to_string()),
            session_id: Some(SessionId::from_raw("s-1")),
            recorded_at: 2_000,
            background: false,
        }],
        versions_total: 2,
        actions: vec![MemoryReviewActionItem {
            action: MemoryReviewAction::ProposeArchive,
            actor: MemoryReviewActor::Agent,
            version_id: VersionId::from_raw("v-2"),
            reason: Some("obsolete".to_string()),
            recorded_at: 2_500,
        }],
        actions_total: 1,
        anchor: Some(MemoryHistoryAnchor {
            session_id: SessionId::from_raw("s-1"),
            event_id: EventId::from_raw("e-1"),
        }),
        anchor_version_id: Some(VersionId::from_raw("v-2")),
        pending_archive_proposal: None,
        pending_supersede: None,
    }));

    assert_roundtrip(&HumanEditRequest {
        memory_id: MemoryId::from_raw("m-1"),
        expected_version: VersionId::from_raw("v-1"),
        category: Category::Preference,
        stance: Stance::Rejected,
        title: "Updated".to_string(),
        body: "Updated body".to_string(),
        reason: "Clarified".to_string(),
        supersede_decision: Some(SupersedeDecision::Decline),
        expected_state: None,
    });

    // `deny_unknown_fields` on all three new request types and nested selector/cursor.
    assert!(
        serde_json::from_value::<HumanMemoriesRequest>(json!({
            "state": "effective",
            "extra": true
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<MemoryListCursor>(json!({
            "recorded_at": 1,
            "memory_id": "m-1",
            "extra": 1
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<HumanMemoryHistoryRequest>(json!({
            "memory_id": "m-1",
            "extra": true
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<HumanEditRequest>(json!({
            "memory_id": "m-1",
            "expected_version": "v-1",
            "category": "fact",
            "stance": "affirmed",
            "title": "t",
            "body": "b",
            "reason": "r",
            "extra": true
        }))
        .is_err()
    );

    // Pre-D1 `PendingReviewItem` JSON lacking `head_provider`/`head_native_session_id` parses as `None`.
    let legacy_review = json!({
        "memory_id": "m-1",
        "scope": "global",
        "project_id": null,
        "lifecycle": "durable",
        "topic_key": null,
        "head_version_id": "v-1",
        "head_state": "proposed",
        "head_category": "fact",
        "head_stance": "affirmed",
        "head_title": "T",
        "head_body": "B",
        "head_reason": "R",
        "head_content_hash": SAMPLE_HASH_HEX,
        "head_recorded_at": 100,
        "head_valid_from": null,
        "head_valid_to": null,
        "head_expires_at": null,
        "head_supersedes_memory_id": null,
        "effective_version_id": null,
        "effective_basis": null,
        "effective_detail": null,
        "pinned_at": null,
        "needs_approval": true,
        "pending_archive_proposal": null,
        "pending_supersede": null,
        "head_evidence": [],
        "effective_evidence_stale": false
    });
    let parsed_review: PendingReviewItem = serde_json::from_value(legacy_review).unwrap();
    assert_eq!(parsed_review.head_provider, None);
    assert_eq!(parsed_review.head_native_session_id, None);
}
