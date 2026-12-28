//! Interactive approval and lifecycle commands: `approve`, `dismiss`, `revoke`, `archive`,
//! `restore`, `pin`, `unpin`, `dismiss-archive` (§3.15).

use std::process::ExitCode;

use clap::Args;
use siltbed_core::api::human::{
    HumanApproveRequest, HumanArchiveRequest, HumanDismissArchiveRequest, HumanDismissRequest,
    HumanDismissSessionRequest, HumanOpenRequest, HumanPinRequest, HumanRestoreRequest,
    HumanReviewRequest, HumanRevokeRequest, HumanUnpinRequest,
};
use siltbed_core::api::memory::{PendingReviewItem, SupersedeDecision, SupersedeTargetSnapshot};
use siltbed_core::api::read::MemoryDetail;
use siltbed_core::api::rpc::{OpenOutcome, OpenTarget};
use siltbed_core::ids::{MemoryId, VersionId};
use siltbed_core::paths::SiltbedPaths;
use siltbed_human_api::HumanClient;

use crate::cli::format::{
    ReviewDisplayFocus, format_opt_ts, format_ts, human_client, parse_session_spec,
    print_approve_outcome, print_archive_outcome, print_batch_dismiss_outcome,
    print_dismiss_archive_outcome, print_dismiss_outcome, print_evidence_briefs, print_pin_outcome,
    print_restore_outcome, print_review_item_full, print_revoke_outcome, print_unpin_outcome,
    report_api_error,
};
use crate::cli::review::{fetch_memory_title, fetch_supersede_title};
use crate::cli::terminal::{self, SupersedeChoice};

#[derive(Debug, Args)]
pub struct ApproveArgs {
    /// Full memory ID to approve.
    pub memory_id: String,

    /// Optional specific version ID (defaults to head, or stale effective version).
    #[arg(long)]
    pub version: Option<String>,

    /// Optional audit reason recorded with the approval.
    #[arg(long)]
    pub reason: Option<String>,
}

#[derive(Debug, Args)]
pub struct DismissArgs {
    /// Full memory ID to dismiss (mutually exclusive with `--session`).
    #[arg(required_unless_present = "session", conflicts_with = "session")]
    pub memory_id: Option<String>,

    /// Dismiss all proposed heads from a session (`<provider>:<native_session_id>`).
    #[arg(long, value_name = "PROVIDER:SESSION")]
    pub session: Option<String>,

    /// Optional specific version ID when dismissing a single memory.
    #[arg(long, conflicts_with = "session")]
    pub version: Option<String>,

    /// Optional audit reason recorded with the dismissal.
    #[arg(long)]
    pub reason: Option<String>,
}

#[derive(Debug, Args)]
pub struct MemoryActionArgs {
    /// Full memory ID.
    pub memory_id: String,

    /// Optional audit reason.
    #[arg(long)]
    pub reason: Option<String>,
}

#[derive(Debug, Args)]
pub struct ArchiveArgs {
    /// Full memory ID to archive.
    pub memory_id: String,

    /// Audit reason for archiving.
    #[arg(long, default_value = "archived by user")]
    pub reason: String,

    /// Optional expected head version ID for optimistic concurrency check.
    #[arg(long)]
    pub expected_version: Option<String>,
}

struct PreparedApproval {
    memory_id: MemoryId,
    version_id: VersionId,
    content_hash: [u8; 32],
    pending_supersede: Option<SupersedeTargetSnapshot>,
}

pub async fn run_approve(paths: &SiltbedPaths, args: ApproveArgs) -> ExitCode {
    if terminal::require_interactive().is_err() {
        return ExitCode::FAILURE;
    }

    let memory_id = MemoryId::from_raw(args.memory_id);
    let requested_version = args.version.map(VersionId::from_raw);
    let client = human_client(paths);

    // Prefer the review queue snapshot so we have exact `content_hash`, persisted gate
    // `denial_reasons`, and any `pending_supersede` target snapshot.
    let review_item = match find_pending_review(&client, &memory_id).await {
        Ok(item) => item,
        Err(code) => return code,
    };

    let prepared = match prepare_approval(
        &client,
        &memory_id,
        requested_version.as_ref(),
        review_item.as_ref(),
    )
    .await
    {
        Ok(p) => p,
        Err(code) => return code,
    };

    let supersede_decision = match prepared.pending_supersede.as_ref() {
        Some(target) => match terminal::prompt_supersede_decision(target) {
            Ok(SupersedeChoice::ApproveAndSupersede) => Some(SupersedeDecision::Apply {
                expected_target_effective_version: target.effective_version_id.clone(),
            }),
            Ok(SupersedeChoice::ApproveOnly) => Some(SupersedeDecision::Decline),
            Ok(SupersedeChoice::Cancel) => {
                terminal::println("Cancelled.");
                return ExitCode::FAILURE;
            }
            Err(err) => {
                terminal::eprintln(&format!("error: failed to read input: {err}"));
                return ExitCode::FAILURE;
            }
        },
        None => match terminal::confirm_yes("Approve this memory version?") {
            Ok(true) => None,
            Ok(false) => {
                terminal::println("Cancelled.");
                return ExitCode::FAILURE;
            }
            Err(err) => {
                terminal::eprintln(&format!("error: failed to read input: {err}"));
                return ExitCode::FAILURE;
            }
        },
    };

    // Submit the exact `version_id` and `content_hash` that were shown on screen.
    match client
        .approve(&HumanApproveRequest {
            memory_id: prepared.memory_id,
            version_id: prepared.version_id,
            content_hash: prepared.content_hash,
            supersede_decision,
            reason: args.reason,
            expected_state: None,
        })
        .await
    {
        Ok(outcome) => print_approve_outcome(&outcome),
        Err(err) => report_api_error(&err),
    }
}

async fn find_pending_review(
    client: &HumanClient,
    memory_id: &MemoryId,
) -> Result<Option<PendingReviewItem>, ExitCode> {
    let resp = client
        .review(&HumanReviewRequest {
            memory_id: Some(memory_id.clone()),
            limit: Some(1),
            ..HumanReviewRequest::default()
        })
        .await
        .map_err(|err| report_api_error(&err))?;
    Ok(resp.items.into_iter().next())
}

async fn prepare_approval(
    client: &HumanClient,
    memory_id: &MemoryId,
    requested_version: Option<&VersionId>,
    review_item: Option<&PendingReviewItem>,
) -> Result<PreparedApproval, ExitCode> {
    if let Some(item) = review_item {
        let sup_title = fetch_supersede_title(client, item).await;

        let select_effective_detail = match requested_version {
            Some(vid) => item
                .effective_detail
                .as_ref()
                .is_some_and(|eff| &eff.version_id == vid),
            None => {
                !item.needs_approval
                    && item.pending_supersede.is_none()
                    && item.effective_evidence_stale
                    && item.effective_detail.is_some()
            }
        };

        if select_effective_detail && let Some(eff) = item.effective_detail.as_ref() {
            print_review_item_full(item, sup_title.as_deref(), ReviewDisplayFocus::Effective);
            return Ok(PreparedApproval {
                memory_id: item.memory_id.clone(),
                version_id: eff.version_id.clone(),
                content_hash: eff.content_hash,
                pending_supersede: None,
            });
        }

        if requested_version.is_none_or(|vid| vid == &item.head_version_id) {
            print_review_item_full(item, sup_title.as_deref(), ReviewDisplayFocus::Head);
            return Ok(PreparedApproval {
                memory_id: item.memory_id.clone(),
                version_id: item.head_version_id.clone(),
                content_hash: item.head_content_hash,
                pending_supersede: item.pending_supersede.clone(),
            });
        }
    }

    // Fallback for memories not in the pending review queue (e.g. upgrading a `human_verbatim`
    // version to `human_approved`, approving a `dismissed` head, or explicit older version ID).
    let detail = open_memory_for_action(client, memory_id, requested_version.cloned()).await?;
    print_memory_approval_preview(&detail);

    Ok(PreparedApproval {
        memory_id: detail.memory_id,
        version_id: detail.version.meta.version_id,
        content_hash: detail.version.content_hash,
        pending_supersede: None,
    })
}

fn print_memory_approval_preview(detail: &MemoryDetail) {
    terminal::println(&format!("Memory ID:   {}", detail.memory_id));
    let scope = match detail.project_id.as_ref() {
        Some(pid) => format!("{} (project {pid})", detail.scope.as_str()),
        None => detail.scope.as_str().to_string(),
    };
    terminal::println(&format!(
        "Scope:       {scope} lifecycle={}",
        detail.lifecycle.as_str()
    ));
    if let Some(tk) = detail.topic_key.as_deref() {
        terminal::println(&format!("Topic key:   {tk}"));
    }
    let eff = detail
        .effective_version_id
        .as_ref()
        .map_or_else(|| "none".to_string(), ToString::to_string);
    let basis = detail
        .effective_basis
        .map_or("none", siltbed_core::model::EffectiveBasis::as_str);
    terminal::println(&format!(
        "State:       head={} ({}) effective={eff} ({basis}) pinned={}",
        detail.head_version_id,
        detail.head_state.as_str(),
        if detail.pinned_at.is_some() {
            "yes"
        } else {
            "no"
        }
    ));
    terminal::println("Approving this version:");
    terminal::println(&format!("Version ID:  {}", detail.version.meta.version_id));
    terminal::println(&format!(
        "Meta:        category={} stance={}",
        detail.version.meta.category.as_str(),
        detail.version.meta.stance.as_str()
    ));
    terminal::println(&format!(
        "Recorded:    {}",
        format_ts(detail.version.meta.recorded_at)
    ));
    terminal::println(&format!(
        "Valid from:  {}",
        format_opt_ts(detail.version.meta.valid_from)
    ));
    terminal::println(&format!(
        "Valid to:    {}",
        format_opt_ts(detail.version.meta.valid_to)
    ));
    terminal::println(&format!(
        "Expires at:  {}",
        format_opt_ts(detail.version.meta.expires_at)
    ));
    terminal::println(&format!(
        "Title:       {}",
        terminal::sanitize_inline(&detail.version.title)
    ));
    terminal::println("Body:");
    terminal::print_block(&detail.version.body);
    terminal::println(&format!(
        "Reason:      {}",
        terminal::sanitize_inline(&detail.version.reason)
    ));
    print_evidence_briefs(&detail.version.evidence);
}

pub async fn run_dismiss(paths: &SiltbedPaths, args: DismissArgs) -> ExitCode {
    if terminal::require_interactive().is_err() {
        return ExitCode::FAILURE;
    }

    if let Some(session_spec) = args.session {
        return run_dismiss_session(paths, &session_spec, args.reason).await;
    }

    let Some(raw_id) = args.memory_id else {
        terminal::eprintln("error: provide a <memory_id> or `--session <provider>:<session_id>`");
        return ExitCode::FAILURE;
    };

    let memory_id = MemoryId::from_raw(raw_id);
    let requested_version = args.version.map(VersionId::from_raw);
    let client = human_client(paths);

    let detail = match open_memory_for_action(&client, &memory_id, requested_version.clone()).await
    {
        Ok(d) => d,
        Err(code) => return code,
    };
    let target_version = requested_version.unwrap_or_else(|| detail.head_version_id.clone());

    terminal::println(&format!("Memory ID:   {}", detail.memory_id));
    terminal::println(&format!("Version ID:  {target_version}"));
    terminal::println(&format!("Head State:  {}", detail.head_state.as_str()));
    terminal::println(&format!(
        "Title:       {}",
        terminal::sanitize_inline(&detail.version.title)
    ));

    if !confirm_or_cancel("Dismiss this proposed version?") {
        return ExitCode::FAILURE;
    }

    match client
        .dismiss(&HumanDismissRequest {
            memory_id,
            version_id: target_version,
            reason: args.reason,
            expected_state: None,
        })
        .await
    {
        Ok(outcome) => print_dismiss_outcome(&outcome),
        Err(err) => report_api_error(&err),
    }
}

async fn run_dismiss_session(
    paths: &SiltbedPaths,
    session_spec: &str,
    reason: Option<String>,
) -> ExitCode {
    let (provider, native_session_id) = match parse_session_spec(session_spec, "`--session`") {
        Ok(parts) => parts,
        Err(msg) => {
            terminal::eprintln(&format!("error: {msg}"));
            return ExitCode::FAILURE;
        }
    };

    terminal::println(&format!("Target session: {provider}:{native_session_id}"));
    if !confirm_or_cancel("Dismiss all proposed memories from this session?") {
        return ExitCode::FAILURE;
    }

    let client = human_client(paths);
    match client
        .dismiss_session(&HumanDismissSessionRequest {
            provider: provider.to_string(),
            native_session_id: native_session_id.to_string(),
            reason,
        })
        .await
    {
        Ok(outcome) => print_batch_dismiss_outcome(&outcome),
        Err(err) => report_api_error(&err),
    }
}

pub async fn run_revoke(paths: &SiltbedPaths, args: MemoryActionArgs) -> ExitCode {
    if terminal::require_interactive().is_err() {
        return ExitCode::FAILURE;
    }

    let memory_id = MemoryId::from_raw(args.memory_id);
    let client = human_client(paths);

    let detail = match open_memory_for_action(&client, &memory_id, None).await {
        Ok(d) => d,
        Err(code) => return code,
    };

    terminal::println(&format!("Memory ID:   {}", detail.memory_id));
    terminal::println(&format!(
        "Title:       {}",
        terminal::sanitize_inline(&detail.version.title)
    ));
    let eff = detail
        .effective_version_id
        .as_ref()
        .map_or_else(|| "none".to_string(), ToString::to_string);
    let basis = detail
        .effective_basis
        .map_or("none", siltbed_core::model::EffectiveBasis::as_str);
    terminal::println(&format!("Effective:   {eff} ({basis})"));
    if detail.pinned_at.is_some() {
        terminal::println("Note:        this memory is pinned; revoking will also unpin it.");
    }

    if !confirm_or_cancel("Revoke the effective version of this memory?") {
        return ExitCode::FAILURE;
    }

    match client
        .revoke(&HumanRevokeRequest {
            memory_id,
            reason: args.reason,
            expected_state: None,
        })
        .await
    {
        Ok(outcome) => print_revoke_outcome(&outcome),
        Err(err) => report_api_error(&err),
    }
}

pub async fn run_archive(paths: &SiltbedPaths, args: ArchiveArgs) -> ExitCode {
    if terminal::require_interactive().is_err() {
        return ExitCode::FAILURE;
    }

    let memory_id = MemoryId::from_raw(args.memory_id);
    let expected_version = args.expected_version.map(VersionId::from_raw);
    let client = human_client(paths);

    let detail = match open_memory_for_action(&client, &memory_id, None).await {
        Ok(d) => d,
        Err(code) => return code,
    };

    terminal::println(&format!("Memory ID:   {}", detail.memory_id));
    terminal::println(&format!("Head Ver:    {}", detail.head_version_id));
    terminal::println(&format!(
        "Title:       {}",
        terminal::sanitize_inline(&detail.version.title)
    ));
    terminal::println(&format!(
        "Reason:      {}",
        terminal::sanitize_inline(&args.reason)
    ));

    if !confirm_or_cancel("Archive this memory?") {
        return ExitCode::FAILURE;
    }

    match client
        .archive(&HumanArchiveRequest {
            memory_id,
            expected_version,
            reason: args.reason,
            expected_state: None,
        })
        .await
    {
        Ok(outcome) => print_archive_outcome(&outcome),
        Err(err) => report_api_error(&err),
    }
}

pub async fn run_restore(paths: &SiltbedPaths, args: MemoryActionArgs) -> ExitCode {
    if terminal::require_interactive().is_err() {
        return ExitCode::FAILURE;
    }

    let memory_id = MemoryId::from_raw(args.memory_id);
    let client = human_client(paths);

    let detail = match open_memory_for_action(&client, &memory_id, None).await {
        Ok(d) => d,
        Err(code) => return code,
    };

    terminal::println(&format!("Memory ID:   {}", detail.memory_id));
    terminal::println(&format!(
        "Title:       {}",
        terminal::sanitize_inline(&detail.version.title)
    ));
    if let Some(at) = detail.archived_at {
        terminal::println(&format!("Archived at: {}", format_ts(at)));
    }
    if let Some(sup) = detail.superseded_by.as_ref() {
        terminal::println(&format!("Superseded:  by {sup}"));
    }

    if !confirm_or_cancel("Restore this memory?") {
        return ExitCode::FAILURE;
    }

    match client
        .restore(&HumanRestoreRequest {
            memory_id,
            reason: args.reason,
            expected_state: None,
        })
        .await
    {
        Ok(outcome) => print_restore_outcome(&outcome),
        Err(err) => report_api_error(&err),
    }
}

pub async fn run_pin(paths: &SiltbedPaths, args: MemoryActionArgs) -> ExitCode {
    if terminal::require_interactive().is_err() {
        return ExitCode::FAILURE;
    }

    let memory_id = MemoryId::from_raw(args.memory_id);
    let client = human_client(paths);

    let detail = match open_memory_for_action(&client, &memory_id, None).await {
        Ok(d) => d,
        Err(code) => return code,
    };

    terminal::println(&format!("Memory ID:   {}", detail.memory_id));
    terminal::println(&format!(
        "Title:       {}",
        terminal::sanitize_inline(&detail.version.title)
    ));
    let eff = detail
        .effective_version_id
        .as_ref()
        .map_or_else(|| "none".to_string(), ToString::to_string);
    terminal::println(&format!("Effective:   {eff}"));

    if !confirm_or_cancel("Pin this memory?") {
        return ExitCode::FAILURE;
    }

    match client
        .pin(&HumanPinRequest {
            memory_id,
            reason: args.reason,
            expected_state: None,
        })
        .await
    {
        Ok(outcome) => print_pin_outcome(&outcome),
        Err(err) => report_api_error(&err),
    }
}

pub async fn run_unpin(paths: &SiltbedPaths, args: MemoryActionArgs) -> ExitCode {
    if terminal::require_interactive().is_err() {
        return ExitCode::FAILURE;
    }

    let memory_id = MemoryId::from_raw(args.memory_id);
    let client = human_client(paths);

    let title = fetch_memory_title(&client, &memory_id).await;
    terminal::println(&format!("Memory ID:   {memory_id}"));
    if let Some(t) = title.as_deref() {
        terminal::println(&format!("Title:       {}", terminal::sanitize_inline(t)));
    }

    if !confirm_or_cancel("Unpin this memory?") {
        return ExitCode::FAILURE;
    }

    match client
        .unpin(&HumanUnpinRequest {
            memory_id,
            reason: args.reason,
            expected_state: None,
        })
        .await
    {
        Ok(outcome) => print_unpin_outcome(&outcome),
        Err(err) => report_api_error(&err),
    }
}

pub async fn run_dismiss_archive(paths: &SiltbedPaths, args: MemoryActionArgs) -> ExitCode {
    if terminal::require_interactive().is_err() {
        return ExitCode::FAILURE;
    }

    let memory_id = MemoryId::from_raw(args.memory_id);
    let client = human_client(paths);

    let title = fetch_memory_title(&client, &memory_id).await;
    terminal::println(&format!("Memory ID:   {memory_id}"));
    if let Some(t) = title.as_deref() {
        terminal::println(&format!("Title:       {}", terminal::sanitize_inline(t)));
    }

    if !confirm_or_cancel("Dismiss the pending archive proposal for this memory?") {
        return ExitCode::FAILURE;
    }

    match client
        .dismiss_archive(&HumanDismissArchiveRequest {
            memory_id,
            reason: args.reason,
            expected_state: None,
        })
        .await
    {
        Ok(outcome) => print_dismiss_archive_outcome(&outcome),
        Err(err) => report_api_error(&err),
    }
}

async fn open_memory_for_action(
    client: &HumanClient,
    memory_id: &MemoryId,
    version_id: Option<VersionId>,
) -> Result<MemoryDetail, ExitCode> {
    let outcome = client
        .open(&HumanOpenRequest {
            target: OpenTarget::Memory {
                memory_id: memory_id.clone(),
                version_id,
            },
            include_human_only_states: true,
        })
        .await
        .map_err(|err| report_api_error(&err))?;

    match outcome {
        OpenOutcome::Memory(detail) => Ok(*detail),
        OpenOutcome::MemoryNotFound => {
            terminal::eprintln("error: not_found: memory not found");
            Err(ExitCode::FAILURE)
        }
        OpenOutcome::VersionNotFound => {
            terminal::eprintln("error: not_found: requested memory version not found");
            Err(ExitCode::FAILURE)
        }
        OpenOutcome::VersionDismissed => {
            terminal::eprintln("error: version_dismissed: requested memory version was dismissed");
            Err(ExitCode::FAILURE)
        }
        OpenOutcome::Events(_) => {
            terminal::eprintln("error: unexpected response for memory target");
            Err(ExitCode::FAILURE)
        }
    }
}

fn confirm_or_cancel(prompt: &str) -> bool {
    match terminal::confirm_yes(prompt) {
        Ok(true) => true,
        Ok(false) => {
            terminal::println("Cancelled.");
            false
        }
        Err(err) => {
            terminal::eprintln(&format!("error: failed to read input: {err}"));
            false
        }
    }
}
