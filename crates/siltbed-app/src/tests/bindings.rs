//! TypeScript binding generation & freshness test (`apps/desktop/ui/src/bindings/`, §3.1, §11.3).
//!
//! - Uses `ts-rs` (dev-dependency only) to render every public display/input/error type.
//! - Verifies NO generated binding uses `bigint` (all timestamps and counts are `number`).
//! - By default asserts that every `.ts` file under `apps/desktop/ui/src/bindings/` matches the
//!   generated output byte-for-byte with zero stale files.
//! - When `SILTBED_UPDATE_BINDINGS=1` is set, writes/updates the directory instead.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use ts_rs::{Config, TS};

use crate::d2_types::{
    AddedKindView, ListSessionsInput, OwnWordsPartView, OwnWordsView, SearchEventHitView,
    SearchEventSessionView, SearchHighlightSpanView, SearchHitView, SearchInput, SearchLayerInput,
    SearchMatchQualityView, SearchMemoryDestinationView, SearchMemoryHitView, SearchResultView,
    SearchSemanticModeView, SessionEventCursorView, SessionEventItemView, SessionEventsInput,
    SessionEventsOutcomeView, SessionEventsPageView, SessionEventsPositionInput,
    SessionListCursorView, SessionListItemView, SessionMemoriesInput, SessionMemoriesOutcomeView,
    SessionMemoriesPageView, SessionMemoryEffectiveBodyView, SessionMemoryEvidenceView,
    SessionMemoryItemView, SessionMemoryPlacementView, SessionParentFilterInput,
    SessionTitleSourceView, SessionsPageView,
};
use crate::d3_types::{
    BuiltinModelFileStateView, BuiltinModelView, ConsentProjectNameView, DaemonReloadStateView,
    DisableEmbeddingInput, EgressScopeStatsView, EmbeddingActionResultView, EmbeddingCatalogView,
    EmbeddingConfigStateView, EmbeddingConfigSummaryView, EmbeddingConsentPreviewInput,
    EmbeddingConsentPreviewView, EmbeddingConsentStateView, EmbeddingConsentSummaryView,
    EmbeddingProjectBlockReasonView, EmbeddingProjectItemView, EmbeddingProjectsView,
    EmbeddingQueryStateView, EmbeddingRemoteStatusView, EmbeddingStatusView,
    EmbeddingWorkerStateView, ExpectedAccessPolicyInput, ExpectedEmbeddingConfigInput,
    ExpectedSourceStateInput, GrantRemoteConsentInput, InvalidEmbeddingProfileView,
    MergedEmbeddingProjectView, ModelDownloadStatusView, RemoteKeyStateView, RemoteProfileView,
    ResetSourceDirInput, RevokeRemoteConsentInput, RevokeRemoteConsentResultView,
    SaveRemoteProviderInput, SetAccessPolicyInput, SetSourceDirInput, SetSourceDirOutcomeView,
    SetSourceEnabledInput, SourceStatusView, SourcesView, StartModelDownloadInput,
    UseBuiltinModelInput, UseRemoteProviderInput,
};
use crate::d4_types::{
    BackupResultView, CleanupStepStatusView, DeletedMemoryReasonView, MaintenanceActivityView,
    MaintenanceBackupView, MaintenanceOverviewView, MemoryImportSummaryView,
    PurgeCleanupDetailsView, PurgeCleanupView, PurgeDeletedMemoryView, PurgeEventPreviewView,
    PurgeExecuteInput, PurgeExecuteOutcomeView, PurgePlanOutcomeView, PurgePlanView,
    PurgeProjectPreviewView, PurgeResultView, PurgeRetainedMemoryNoticeView,
    PurgeRetainedMemoryView, PurgeSessionPreviewView, PurgeSupersededMemoryView, PurgeTargetInput,
    RetainedMemoryReasonView, ScanResultView, UndoActionView, UndoMemoryPlanView,
    UndoMemoryResultView, UndoPlanView, UndoSessionExecuteInput, UndoSessionOutcomeView,
    UndoSessionPlanInput, UndoSessionPlanOutcomeView, UndoSessionReportView, UndoSkipReasonView,
    UndoSkippedMemoryView,
};
use crate::error::{AppError, AppErrorKind};
use crate::gate::PresenceStatusView;
use crate::reflect_types::{
    AssignReflectSourceInput, ConfiguredReflectAgentView, GrantReflectConsentInput,
    GrantReflectConsentSourceInput, InvalidReflectEngineView, ReflectActionResultView,
    ReflectAdditionalPartyProjectView, ReflectApiEngineView, ReflectConfigSourcesView,
    ReflectConfigStateView, ReflectConfigSummaryView, ReflectConsentPreviewInput,
    ReflectConsentPreviewView, ReflectConsentRevokeResultView, ReflectConsentSourceView,
    ReflectConsentView, ReflectEngineKindView, ReflectEnginesView, ReflectLocalAgentKindView,
    ReflectLocalAgentView, ReflectRunResultView, ReflectSaveApiResultView,
    ReflectSetAgentResultView, ReflectSourceProviderView, ReflectSourceStatusView,
    ReflectStatusView, ReflectTestResultView, ReflectTestStatusView, ReflectWorkerStateView,
    SaveReflectApiInput, SetReflectAgentInput, TestReflectEngineInput,
};
use crate::types::{
    AccessPolicyView, AgentAccessModeView, AnchorView, ApproveInput, ApproveOutcomeView,
    ArchiveInput, ArchiveOutcomeView, AuthorKindView, BatchApproveInput, BatchApproveItemInput,
    BatchApproveItemResult, BatchApproveItemStatus, BatchApproveResultView, BatchApproveSkipReason,
    BatchDismissInput, BatchDismissItemInput, BatchDismissItemResult, BatchDismissItemStatus,
    BatchDismissOutcomeView, BatchDismissResultView, BatchDismissSkipReason, ConnectionState,
    ConnectionStatusView, DaemonStatusView, DenialReasonView, DismissArchiveOutcomeView,
    DismissInput, DismissOutcomeView, DismissSessionInput, EditAndApproveInput,
    EditAndApproveOutcomeView, EffectiveBasisView, EffectiveVersionReviewView, EventContextInput,
    EventContextOutcomeView, EventTextView, EventWindowView, EvidenceBriefView,
    EvidenceSummaryView, ExpectedMemoryStateInput, ExpectedSupersedeTargetInput, HeadStateView,
    IssueCountView, ListMemoriesInput, MemoriesPageView, MemoryCategoryView, MemoryDetailInput,
    MemoryDetailOutcomeView, MemoryDetailView, MemoryIdReasonInput, MemoryLifecycleView,
    MemoryListCursorView, MemoryListItemView, MemoryListStateInput, MemoryProjectFilterInput,
    MemoryRefView, MemoryScopeView, MemoryStanceView, OpenedVersionView,
    PendingArchiveProposalView, PendingReviewItemView, PendingReviewsPageView, PinOutcomeView,
    ProjectAliasKindView, ProjectAliasView, ProjectKindView, ProjectSummaryView, QuotedSpanView,
    RefKindView, RememberVersionStateView, RestoreOutcomeView, ReviewActionItemView,
    ReviewActionKindView, ReviewActorView, ReviewCursorView, ReviewFilterInput, RevokeOutcomeView,
    SourceErrorView, SourceStateView, SupersedeDecisionInput, SupersedeTargetView,
    TranscriptRoleView, UnpinOutcomeView, VersionHistoryItemView,
};

const UPDATE_ENV: &str = "SILTBED_UPDATE_BINDINGS";

fn bindings_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../apps/desktop/ui/src/bindings")
}

fn collect_expected_bindings() -> BTreeMap<String, String> {
    let cfg = Config::default();
    let mut files: BTreeMap<String, String> = BTreeMap::new();
    let mut type_names: Vec<String> = Vec::new();

    macro_rules! register {
        ($($ty:ty),* $(,)?) => {
            $(
                let file_path = <$ty as TS>::output_path()
                    .expect(concat!("missing ts output path for ", stringify!($ty)));
                let file_name = file_path
                    .file_name()
                    .expect("file name")
                    .to_string_lossy()
                    .into_owned();
                let mut content = <$ty as TS>::export_to_string(&cfg)
                    .expect(concat!("export ts for ", stringify!($ty)));
                if !content.ends_with('\n') {
                    content.push('\n');
                }
                assert!(
                    !content.contains("bigint"),
                    "TypeScript binding for {} must use `number`, not `bigint`:\n{content}",
                    stringify!($ty)
                );
                let type_name = file_name.trim_end_matches(".ts").to_string();
                type_names.push(type_name);
                files.insert(file_name, content);
            )*
        };
    }

    register!(
        AccessPolicyView,
        AddedKindView,
        AgentAccessModeView,
        AnchorView,
        AppError,
        AppErrorKind,
        ApproveInput,
        ApproveOutcomeView,
        ArchiveInput,
        ArchiveOutcomeView,
        AssignReflectSourceInput,
        AuthorKindView,
        BackupResultView,
        BatchApproveInput,
        BatchApproveItemInput,
        BatchApproveItemResult,
        BatchApproveItemStatus,
        BatchApproveResultView,
        BatchApproveSkipReason,
        BatchDismissInput,
        BatchDismissItemInput,
        BatchDismissItemResult,
        BatchDismissItemStatus,
        BatchDismissOutcomeView,
        BatchDismissResultView,
        BatchDismissSkipReason,
        BuiltinModelFileStateView,
        BuiltinModelView,
        CleanupStepStatusView,
        ConfiguredReflectAgentView,
        ConnectionState,
        ConnectionStatusView,
        ConsentProjectNameView,
        DaemonReloadStateView,
        DaemonStatusView,
        DeletedMemoryReasonView,
        DenialReasonView,
        DisableEmbeddingInput,
        DismissArchiveOutcomeView,
        DismissInput,
        DismissOutcomeView,
        DismissSessionInput,
        EditAndApproveInput,
        EditAndApproveOutcomeView,
        EffectiveBasisView,
        EffectiveVersionReviewView,
        EgressScopeStatsView,
        EmbeddingActionResultView,
        EmbeddingCatalogView,
        EmbeddingConfigStateView,
        EmbeddingConfigSummaryView,
        EmbeddingConsentPreviewInput,
        EmbeddingConsentPreviewView,
        EmbeddingConsentStateView,
        EmbeddingConsentSummaryView,
        EmbeddingProjectBlockReasonView,
        EmbeddingProjectItemView,
        EmbeddingProjectsView,
        EmbeddingQueryStateView,
        EmbeddingRemoteStatusView,
        EmbeddingStatusView,
        EmbeddingWorkerStateView,
        EventContextInput,
        EventContextOutcomeView,
        EventTextView,
        EventWindowView,
        EvidenceBriefView,
        EvidenceSummaryView,
        ExpectedAccessPolicyInput,
        ExpectedEmbeddingConfigInput,
        ExpectedMemoryStateInput,
        ExpectedSourceStateInput,
        ExpectedSupersedeTargetInput,
        GrantReflectConsentInput,
        GrantReflectConsentSourceInput,
        GrantRemoteConsentInput,
        HeadStateView,
        InvalidEmbeddingProfileView,
        InvalidReflectEngineView,
        IssueCountView,
        ListMemoriesInput,
        ListSessionsInput,
        MaintenanceActivityView,
        MaintenanceBackupView,
        MaintenanceOverviewView,
        MemoriesPageView,
        MemoryCategoryView,
        MemoryDetailInput,
        MemoryDetailOutcomeView,
        MemoryDetailView,
        MemoryIdReasonInput,
        MemoryImportSummaryView,
        MemoryLifecycleView,
        MemoryListCursorView,
        MemoryListItemView,
        MemoryListStateInput,
        MemoryProjectFilterInput,
        MemoryRefView,
        MemoryScopeView,
        MemoryStanceView,
        MergedEmbeddingProjectView,
        ModelDownloadStatusView,
        OpenedVersionView,
        OwnWordsPartView,
        OwnWordsView,
        PendingArchiveProposalView,
        PendingReviewItemView,
        PendingReviewsPageView,
        PinOutcomeView,
        PresenceStatusView,
        ProjectAliasKindView,
        ProjectAliasView,
        ProjectKindView,
        ProjectSummaryView,
        PurgeCleanupDetailsView,
        PurgeCleanupView,
        PurgeDeletedMemoryView,
        PurgeEventPreviewView,
        PurgeExecuteInput,
        PurgeExecuteOutcomeView,
        PurgePlanOutcomeView,
        PurgePlanView,
        PurgeProjectPreviewView,
        PurgeResultView,
        PurgeRetainedMemoryNoticeView,
        PurgeRetainedMemoryView,
        PurgeSessionPreviewView,
        PurgeSupersededMemoryView,
        PurgeTargetInput,
        QuotedSpanView,
        RefKindView,
        ReflectActionResultView,
        ReflectAdditionalPartyProjectView,
        ReflectApiEngineView,
        ReflectConfigSourcesView,
        ReflectConfigStateView,
        ReflectConfigSummaryView,
        ReflectConsentPreviewInput,
        ReflectConsentPreviewView,
        ReflectConsentRevokeResultView,
        ReflectConsentSourceView,
        ReflectConsentView,
        ReflectEngineKindView,
        ReflectEnginesView,
        ReflectLocalAgentKindView,
        ReflectLocalAgentView,
        ReflectRunResultView,
        ReflectSaveApiResultView,
        ReflectSetAgentResultView,
        ReflectSourceProviderView,
        ReflectSourceStatusView,
        ReflectStatusView,
        ReflectTestResultView,
        ReflectTestStatusView,
        ReflectWorkerStateView,
        RememberVersionStateView,
        RemoteKeyStateView,
        RemoteProfileView,
        ResetSourceDirInput,
        RestoreOutcomeView,
        RetainedMemoryReasonView,
        ReviewActionItemView,
        ReviewActionKindView,
        ReviewActorView,
        ReviewCursorView,
        ReviewFilterInput,
        RevokeOutcomeView,
        RevokeRemoteConsentInput,
        RevokeRemoteConsentResultView,
        SaveReflectApiInput,
        SaveRemoteProviderInput,
        ScanResultView,
        SearchEventHitView,
        SearchEventSessionView,
        SearchHighlightSpanView,
        SearchHitView,
        SearchInput,
        SearchLayerInput,
        SearchMatchQualityView,
        SearchMemoryDestinationView,
        SearchMemoryHitView,
        SearchResultView,
        SearchSemanticModeView,
        SessionEventCursorView,
        SessionEventItemView,
        SessionEventsInput,
        SessionEventsOutcomeView,
        SessionEventsPageView,
        SessionEventsPositionInput,
        SessionListCursorView,
        SessionListItemView,
        SessionMemoriesInput,
        SessionMemoriesOutcomeView,
        SessionMemoriesPageView,
        SessionMemoryEffectiveBodyView,
        SessionMemoryEvidenceView,
        SessionMemoryItemView,
        SessionMemoryPlacementView,
        SessionParentFilterInput,
        SessionTitleSourceView,
        SessionsPageView,
        SetAccessPolicyInput,
        SetReflectAgentInput,
        SetSourceDirInput,
        SetSourceDirOutcomeView,
        SetSourceEnabledInput,
        SourceErrorView,
        SourceStateView,
        SourceStatusView,
        SourcesView,
        StartModelDownloadInput,
        SupersedeDecisionInput,
        SupersedeTargetView,
        TestReflectEngineInput,
        TranscriptRoleView,
        UndoActionView,
        UndoMemoryPlanView,
        UndoMemoryResultView,
        UndoPlanView,
        UndoSessionExecuteInput,
        UndoSessionOutcomeView,
        UndoSessionPlanInput,
        UndoSessionPlanOutcomeView,
        UndoSessionReportView,
        UndoSkipReasonView,
        UndoSkippedMemoryView,
        UnpinOutcomeView,
        UseBuiltinModelInput,
        UseRemoteProviderInput,
        VersionHistoryItemView,
    );

    type_names.sort();
    let mut index =
        String::from("// This file was generated by `siltbed-app`. Do not edit manually.\n");
    for name in type_names {
        let _ = writeln!(index, "export type {{ {name} }} from \"./{name}\";");
    }
    files.insert("index.ts".to_string(), index);

    files
}

#[test]
fn typescript_bindings_are_up_to_date_and_use_number_not_bigint() {
    let expected = collect_expected_bindings();
    let dir = bindings_dir();

    if std::env::var(UPDATE_ENV).as_deref() == Ok("1") {
        fs::create_dir_all(&dir).expect("create bindings dir");
        for (name, content) in &expected {
            fs::write(dir.join(name), content).expect("write binding file");
        }
        for entry in fs::read_dir(&dir).expect("read bindings dir") {
            let entry = entry.expect("dir entry");
            let file_name = entry.file_name().to_string_lossy().into_owned();
            if Path::new(&file_name)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("ts"))
                && !expected.contains_key(&file_name)
            {
                fs::remove_file(entry.path()).expect("remove stale binding file");
            }
        }
        return;
    }

    assert!(
        dir.is_dir(),
        "TypeScript bindings directory {} is missing; run `{UPDATE_ENV}=1 cargo test -p siltbed-app typescript_bindings`",
        dir.display()
    );

    let mut actual = BTreeMap::new();
    for entry in fs::read_dir(&dir).expect("read bindings dir") {
        let entry = entry.expect("dir entry");
        let file_name = entry.file_name().to_string_lossy().into_owned();
        if Path::new(&file_name)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("ts"))
        {
            let content = fs::read_to_string(entry.path()).expect("read binding file");
            actual.insert(file_name, content);
        }
    }

    for (name, exp_content) in &expected {
        let Some(act_content) = actual.get(name) else {
            panic!(
                "missing TypeScript binding file `{name}`; regenerate with `{UPDATE_ENV}=1 cargo test -p siltbed-app typescript_bindings`"
            );
        };
        assert_eq!(
            act_content, exp_content,
            "stale TypeScript binding file `{name}`; regenerate with `{UPDATE_ENV}=1 cargo test -p siltbed-app typescript_bindings`"
        );
    }

    for name in actual.keys() {
        assert!(
            expected.contains_key(name),
            "unexpected stale TypeScript binding file `{name}`; regenerate with `{UPDATE_ENV}=1 cargo test -p siltbed-app typescript_bindings`"
        );
    }
}
