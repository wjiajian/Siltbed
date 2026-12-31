//! Review queue listing and interactive processing (`silt review [--interactive]`, §3.15).

use std::process::ExitCode;

use clap::{Args, ValueEnum};
use siltbed_core::api::human::{
    HumanApproveRequest, HumanArchiveRequest, HumanDismissArchiveRequest, HumanDismissRequest,
    HumanOpenRequest, HumanReviewRequest, HumanRevokeRequest, ReviewCursor,
};
use siltbed_core::api::memory::{PendingReviewFilter, PendingReviewItem, SupersedeDecision};
use siltbed_core::api::rpc::{OpenOutcome, OpenTarget};
use siltbed_core::ids::{MemoryId, ProjectId};
use siltbed_core::model::{HeadState, Scope};
use siltbed_core::paths::SiltbedPaths;
use siltbed_human_api::HumanClient;

use crate::cli::format::{
    ReviewDisplayFocus, enforce_read_terminal_policy, format_opt_ts, format_ts, human_client,
    print_approve_outcome, print_archive_outcome, print_dismiss_archive_outcome,
    print_dismiss_outcome, print_review_item_full, print_revoke_outcome, report_api_error,
};
use crate::cli::terminal::{self, SupersedeChoice};

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum ScopeArg {
    Global,
    Project,
}

impl From<ScopeArg> for Scope {
    fn from(value: ScopeArg) -> Self {
        match value {
            ScopeArg::Global => Self::Global,
            ScopeArg::Project => Self::Project,
        }
    }
}

#[derive(Debug, Args)]
pub struct ReviewArgs {
    /// Interactively approve, dismiss, archive, or reconfirm pending items (requires a terminal).
    #[arg(long, short = 'i')]
    pub interactive: bool,

    /// Filter by scope (`global` or `project`).
    #[arg(long, value_enum)]
    pub scope: Option<ScopeArg>,

    /// Filter by project ID.
    #[arg(long)]
    pub project: Option<String>,

    /// Filter by provider name.
    #[arg(long)]
    pub provider: Option<String>,

    /// Filter by native session ID.
    #[arg(long)]
    pub session: Option<String>,

    /// Maximum total number of pending review items to show/process (defaults to all).
    #[arg(long)]
    pub limit: Option<usize>,
}

pub async fn run_review(paths: &SiltbedPaths, args: ReviewArgs) -> ExitCode {
    if args.interactive && terminal::require_interactive().is_err() {
        return ExitCode::FAILURE;
    }

    let client = human_client(paths);
    if !args.interactive && enforce_read_terminal_policy(&client).await.is_err() {
        return ExitCode::FAILURE;
    }

    if args.limit == Some(0) {
        terminal::println("No pending reviews.");
        return ExitCode::SUCCESS;
    }

    let filter = PendingReviewFilter {
        scope: args.scope.map(Into::into),
        project_id: args.project.map(ProjectId::from_raw),
        provider: args.provider,
        native_session_id: args.session,
        background_only: false,
    };

    if args.interactive {
        run_interactive_review(&client, &filter, args.limit).await
    } else {
        run_list_review(&client, &filter, args.limit).await
    }
}

async fn run_list_review(
    client: &HumanClient,
    filter: &PendingReviewFilter,
    max_items: Option<usize>,
) -> ExitCode {
    let mut cursor: Option<ReviewCursor> = None;
    let mut shown: usize = 0;
    let mut first_page = true;

    'pages: loop {
        let page_limit = max_items.map(|cap| cap.saturating_sub(shown));
        if page_limit == Some(0) {
            break;
        }

        let resp = match client
            .review(&HumanReviewRequest {
                filter: filter.clone(),
                limit: page_limit,
                cursor: cursor.clone(),
                ..HumanReviewRequest::default()
            })
            .await
        {
            Ok(r) => r,
            Err(err) => return report_api_error(&err),
        };

        if first_page {
            first_page = false;
            if resp.items.is_empty() {
                terminal::println("No pending reviews.");
                return ExitCode::SUCCESS;
            }
            terminal::println(&format!("Pending reviews: {}", resp.total));
        }

        if resp.items.is_empty() {
            break;
        }

        for item in &resp.items {
            shown += 1;
            print_review_summary(shown, item);
            if max_items.is_some_and(|cap| shown >= cap) {
                break 'pages;
            }
        }

        cursor = resp.next_cursor;
        if cursor.is_none() {
            break;
        }
    }

    if shown > 0 {
        terminal::blank_line();
        terminal::println("Run `silt review -i` to review items one by one.");
    }

    ExitCode::SUCCESS
}

fn print_review_summary(index: usize, item: &PendingReviewItem) {
    let mut tags = Vec::new();
    if item.needs_approval {
        tags.push("needs_approval");
    }
    if item.pending_supersede.is_some() {
        tags.push("pending_supersede");
    }
    if item.pending_archive_proposal.is_some() {
        tags.push("pending_archive");
    }
    if item.effective_evidence_stale {
        tags.push("stale_evidence");
    }
    if item.pinned_at.is_some() {
        tags.push("pinned");
    }
    let scope = match item.project_id.as_ref() {
        Some(pid) => format!("project:{pid}"),
        None => "global".to_string(),
    };
    terminal::blank_line();
    terminal::println(&format!(
        "[{index}] {} (head {}) [{}] scope={scope} {}/{} recorded={}",
        item.memory_id,
        item.head_version_id,
        tags.join(", "),
        item.head_category.as_str(),
        item.head_stance.as_str(),
        format_ts(item.head_recorded_at)
    ));
    terminal::println(&format!(
        "    title: {}",
        terminal::sanitize_inline(&item.head_title)
    ));
    terminal::println(&format!(
        "    validity: valid_from={} valid_to={} expires_at={}",
        format_opt_ts(item.head_valid_from),
        format_opt_ts(item.head_valid_to),
        format_opt_ts(item.head_expires_at)
    ));
    if let Some(sup) = item.pending_supersede.as_ref() {
        terminal::println(&format!("    supersedes: {}", sup.memory_id));
    }
    if let Some(arch) = item.pending_archive_proposal.as_ref() {
        terminal::println(&format!(
            "    archive_proposal: {}",
            terminal::sanitize_inline(arch.reason.as_deref().unwrap_or("(no reason)"))
        ));
    }
}

async fn run_interactive_review(
    client: &HumanClient,
    filter: &PendingReviewFilter,
    max_items: Option<usize>,
) -> ExitCode {
    let mut cursor: Option<ReviewCursor> = None;
    let mut processed: usize = 0;
    let mut initial_total: usize = 0;
    let mut first_page = true;
    let mut had_error = false;

    loop {
        let page_limit = max_items.map(|cap| cap.saturating_sub(processed));
        if page_limit == Some(0) {
            break;
        }

        let resp = match client
            .review(&HumanReviewRequest {
                filter: filter.clone(),
                limit: page_limit,
                cursor: cursor.clone(),
                ..HumanReviewRequest::default()
            })
            .await
        {
            Ok(r) => r,
            Err(err) => return report_api_error(&err),
        };

        if first_page {
            first_page = false;
            if resp.items.is_empty() {
                terminal::println("No pending reviews.");
                return ExitCode::SUCCESS;
            }
            initial_total = resp.total;
            terminal::println(&format!(
                "Interactive review: {initial_total} pending item(s)."
            ));
        }

        if resp.items.is_empty() {
            break;
        }

        let mut stopped = false;
        for item in &resp.items {
            processed += 1;
            terminal::blank_line();
            terminal::println(&format!("=== Item {processed} / {initial_total} ==="));

            let sup_title = fetch_supersede_title(client, item).await;
            print_review_item_full(item, sup_title.as_deref(), ReviewDisplayFocus::Interactive);

            let action = match prompt_review_action(item) {
                Ok(a) => a,
                Err(err) => {
                    terminal::eprintln(&format!("error: failed to read input: {err}"));
                    return ExitCode::FAILURE;
                }
            };

            if matches!(action, ReviewAction::Quit) {
                terminal::println("Review stopped.");
                stopped = true;
                break;
            }

            if !execute_review_action(client, item, action).await {
                had_error = true;
            }

            if max_items.is_some_and(|cap| processed >= cap) {
                stopped = true;
                break;
            }
        }

        if stopped {
            break;
        }

        cursor = resp.next_cursor;
        if cursor.is_none() {
            break;
        }
    }

    if had_error {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

async fn execute_review_action(
    client: &HumanClient,
    item: &PendingReviewItem,
    action: ReviewAction,
) -> bool {
    match action {
        ReviewAction::ApproveHead => {
            approve_displayed_head(client, item).await == ExitCode::SUCCESS
        }
        ReviewAction::ReconfirmEffective => {
            reconfirm_displayed_effective(client, item).await == ExitCode::SUCCESS
        }
        ReviewAction::DismissHead => match client
            .dismiss(&HumanDismissRequest {
                memory_id: item.memory_id.clone(),
                version_id: item.head_version_id.clone(),
                reason: None,
                expected_state: None,
            })
            .await
        {
            Ok(o) => print_dismiss_outcome(&o) == ExitCode::SUCCESS,
            Err(err) => {
                let _ = report_api_error(&err);
                false
            }
        },
        ReviewAction::Archive => {
            let reason = item
                .pending_archive_proposal
                .as_ref()
                .and_then(|p| p.reason.clone())
                .unwrap_or_else(|| "confirmed archive during interactive review".to_string());
            match client
                .archive(&HumanArchiveRequest {
                    memory_id: item.memory_id.clone(),
                    expected_version: Some(item.head_version_id.clone()),
                    reason,
                    expected_state: None,
                })
                .await
            {
                Ok(o) => print_archive_outcome(&o) == ExitCode::SUCCESS,
                Err(err) => {
                    let _ = report_api_error(&err);
                    false
                }
            }
        }
        ReviewAction::DismissArchive => match client
            .dismiss_archive(&HumanDismissArchiveRequest {
                memory_id: item.memory_id.clone(),
                reason: None,
                expected_state: None,
            })
            .await
        {
            Ok(o) => print_dismiss_archive_outcome(&o) == ExitCode::SUCCESS,
            Err(err) => {
                let _ = report_api_error(&err);
                false
            }
        },
        ReviewAction::Revoke => match client
            .revoke(&HumanRevokeRequest {
                memory_id: item.memory_id.clone(),
                reason: None,
                expected_state: None,
            })
            .await
        {
            Ok(o) => print_revoke_outcome(&o) == ExitCode::SUCCESS,
            Err(err) => {
                let _ = report_api_error(&err);
                false
            }
        },
        ReviewAction::Skip => {
            terminal::println("Skipped.");
            true
        }
        ReviewAction::Quit => true,
    }
}

enum ReviewAction {
    ApproveHead,
    ReconfirmEffective,
    DismissHead,
    Archive,
    DismissArchive,
    Revoke,
    Skip,
    Quit,
}

fn prompt_review_action(item: &PendingReviewItem) -> std::io::Result<ReviewAction> {
    let mut choices = Vec::new();
    let can_approve_head = item.needs_approval
        || item.pending_supersede.is_some()
        || (item.effective_evidence_stale && item.effective_detail.is_none());
    let can_reconfirm_eff = item.effective_evidence_stale && item.effective_detail.is_some();
    let can_dismiss_head = item.head_state == HeadState::Proposed;
    let has_archive = item.pending_archive_proposal.is_some();
    let has_effective = item.effective_version_id.is_some();

    if can_approve_head {
        choices.push("[a]pprove");
    }
    if can_dismiss_head {
        choices.push("[d]ismiss");
    }
    if can_reconfirm_eff {
        choices.push("[r]econfirm effective");
    }
    if has_archive {
        choices.push("[x] archive");
        choices.push("[k] keep (dismiss archive)");
    }
    if has_effective && (item.effective_evidence_stale || has_archive) {
        choices.push("[v] revoke");
    }
    choices.push("[s]kip");
    choices.push("[q]uit");

    let prompt = format!("Action ({}): ", choices.join(" / "));
    loop {
        let Some(input) = terminal::prompt_line(&prompt)? else {
            return Ok(ReviewAction::Quit);
        };
        match input.to_ascii_lowercase().as_str() {
            "a" | "approve" if can_approve_head => return Ok(ReviewAction::ApproveHead),
            "d" | "dismiss" if can_dismiss_head => return Ok(ReviewAction::DismissHead),
            "r" | "reconfirm" if can_reconfirm_eff => return Ok(ReviewAction::ReconfirmEffective),
            "x" | "archive" if has_archive => return Ok(ReviewAction::Archive),
            "k" | "keep" if has_archive => return Ok(ReviewAction::DismissArchive),
            "v" | "revoke" if has_effective => return Ok(ReviewAction::Revoke),
            "s" | "skip" | "" => return Ok(ReviewAction::Skip),
            "q" | "quit" => return Ok(ReviewAction::Quit),
            _ => terminal::println("Unrecognized choice; please pick one of the listed options."),
        }
    }
}

async fn approve_displayed_head(client: &HumanClient, item: &PendingReviewItem) -> ExitCode {
    let supersede_decision = match item.pending_supersede.as_ref() {
        Some(target) => match terminal::prompt_supersede_decision(target) {
            Ok(SupersedeChoice::ApproveAndSupersede) => Some(SupersedeDecision::Apply {
                expected_target_effective_version: target.effective_version_id.clone(),
            }),
            Ok(SupersedeChoice::ApproveOnly) => Some(SupersedeDecision::Decline),
            Ok(SupersedeChoice::Cancel) => {
                terminal::println("Cancelled.");
                return ExitCode::SUCCESS;
            }
            Err(err) => {
                terminal::eprintln(&format!("error: failed to read input: {err}"));
                return ExitCode::FAILURE;
            }
        },
        None => None,
    };

    // Submit the exact `head_version_id` and `head_content_hash` displayed above.
    match client
        .approve(&HumanApproveRequest {
            memory_id: item.memory_id.clone(),
            version_id: item.head_version_id.clone(),
            content_hash: item.head_content_hash,
            supersede_decision,
            reason: None,
            expected_state: None,
        })
        .await
    {
        Ok(outcome) => print_approve_outcome(&outcome),
        Err(err) => report_api_error(&err),
    }
}

async fn reconfirm_displayed_effective(client: &HumanClient, item: &PendingReviewItem) -> ExitCode {
    let Some(eff) = item.effective_detail.as_ref() else {
        terminal::eprintln("error: no non-head effective version available to reconfirm");
        return ExitCode::FAILURE;
    };

    // Submit the exact effective `version_id` and `content_hash` displayed above.
    match client
        .approve(&HumanApproveRequest {
            memory_id: item.memory_id.clone(),
            version_id: eff.version_id.clone(),
            content_hash: eff.content_hash,
            supersede_decision: None,
            reason: None,
            expected_state: None,
        })
        .await
    {
        Ok(outcome) => print_approve_outcome(&outcome),
        Err(err) => report_api_error(&err),
    }
}

pub async fn fetch_supersede_title(
    client: &HumanClient,
    item: &PendingReviewItem,
) -> Option<String> {
    let target = item.pending_supersede.as_ref()?;
    fetch_memory_title(client, &target.memory_id).await
}

pub async fn fetch_memory_title(client: &HumanClient, memory_id: &MemoryId) -> Option<String> {
    let outcome = client
        .open(&HumanOpenRequest {
            target: OpenTarget::Memory {
                memory_id: memory_id.clone(),
                version_id: None,
            },
            include_human_only_states: true,
        })
        .await
        .ok()?;
    match outcome {
        OpenOutcome::Memory(detail) => Some(detail.version.title),
        _ => None,
    }
}
