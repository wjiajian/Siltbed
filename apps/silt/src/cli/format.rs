//! Shared client constructors, time parsing, and business-outcome formatting for the human CLI.

use std::process::ExitCode;

use siltbed_api::ApiError;
use siltbed_core::api::human::AccessPolicy;
use siltbed_core::api::memory::{
    ApproveOutcome, ArchiveOutcome, BatchDismissOutcome, DismissArchiveOutcome, DismissOutcome,
    EffectiveVersionReviewInfo, EvidenceSummary, PendingReviewItem, PinOutcome, RestoreOutcome,
    RevokeOutcome, SupersedeTargetSnapshot, UnpinOutcome, ValidationFailure,
};
use siltbed_core::api::read::EvidenceBrief;
use siltbed_core::ids::MemoryId;
use siltbed_core::paths::SiltbedPaths;
use siltbed_core::time::{format_utc_ms, parse_rfc3339_ms};
use siltbed_human_api::HumanClient;

use crate::cli::terminal;

/// Construct a `HumanClient` with on-demand daemon spawning via the current executable.
pub fn human_client(paths: &SiltbedPaths) -> HumanClient {
    let client = HumanClient::new(paths.clone());
    match std::env::current_exe() {
        Ok(exe) => client.with_daemon_executable(exe),
        Err(_) => client,
    }
}

/// Fetch the current access policy and enforce `require_terminal` for human read commands that
/// print memory or transcript bodies (`recall`, `open`, `review`, `preview`, §3.5).
pub async fn enforce_read_terminal_policy(client: &HumanClient) -> Result<AccessPolicy, ExitCode> {
    let policy = match client.access().await {
        Ok(p) => p,
        Err(err) => return Err(report_new_route_api_error(&err)),
    };
    if policy.require_terminal && terminal::require_interactive().is_err() {
        return Err(ExitCode::FAILURE);
    }
    Ok(policy)
}

/// Explanation shown when one of the newer human RPC routes (`access`, `access_set`,
/// `agent_bootstrap`, `agent_recall`) returns 404 `not_found`, indicating an older `memoryd`.
pub const OUTDATED_DAEMON_MESSAGE: &str = "running memoryd is older than this `silt` binary and does not support access-mode routes; restart it (`silt stop`) or update it via `silt setup`";

/// Return `true` iff `err` is the daemon's 404 `not_found` route response.
pub fn is_route_not_found(err: &ApiError) -> bool {
    matches!(
        err,
        ApiError::Remote { status, code, .. }
            if status.as_u16() == 404 && code == siltbed_api::routes::error_codes::NOT_FOUND
    )
}

/// Report an `ApiError` from one of the four newer human RPC routes (`access`, `access_set`,
/// `agent_bootstrap`, `agent_recall`), turning 404 `not_found` into an explicit outdated-daemon
/// message without altering `not_found` handling on any other route.
pub fn report_new_route_api_error(err: &ApiError) -> ExitCode {
    if is_route_not_found(err) {
        terminal::eprintln(&format!(
            "error: daemon_outdated: {OUTDATED_DAEMON_MESSAGE}"
        ));
        return ExitCode::FAILURE;
    }
    report_api_error(err)
}

/// Format Unix milliseconds as UTC ISO-8601 (`YYYY-MM-DDTHH:MM:SS.mmmZ`).
pub fn format_ts(ms: i64) -> String {
    format_utc_ms(ms)
}

/// Format an optional Unix millisecond timestamp, rendering absent values explicitly as `none`.
pub fn format_opt_ts(ms: Option<i64>) -> String {
    ms.map_or_else(|| "none".to_string(), format_ts)
}

/// Parse `<provider>:<native_session_id>` shared by `dismiss --session` and `undo-session`.
pub fn parse_session_spec<'a>(raw: &'a str, label: &str) -> Result<(&'a str, &'a str), String> {
    let Some((provider, native_session_id)) = raw.split_once(':') else {
        return Err(format!(
            "invalid {label} value: expected `<provider>:<native_session_id>`"
        ));
    };
    if provider.is_empty() || native_session_id.is_empty() {
        return Err(format!(
            "invalid {label} value: both provider and session ID must be non-empty"
        ));
    }
    Ok((provider, native_session_id))
}

/// Parse an RFC 3339 timestamp, `YYYY-MM-DD` date (midnight UTC), or integer epoch milliseconds.
pub fn parse_time_arg(raw: &str, flag: &str) -> Result<i64, String> {
    let trimmed = raw.trim();
    if let Some(ms) = parse_rfc3339_ms(trimmed) {
        return Ok(ms);
    }
    if trimmed.len() == 10
        && let Some(ms) = parse_rfc3339_ms(&format!("{trimmed}T00:00:00Z"))
    {
        return Ok(ms);
    }
    if let Ok(ms) = trimmed.parse::<i64>() {
        return Ok(ms);
    }
    Err(format!(
        "invalid {flag} value: expected RFC 3339 timestamp, YYYY-MM-DD, or Unix epoch milliseconds"
    ))
}

/// Print a concise, non-leaking RPC error message and return a non-zero exit code.
pub fn report_api_error(err: &ApiError) -> ExitCode {
    match err {
        ApiError::SandboxBlocked { path } => {
            terminal::eprintln(&format!(
                "error: sandbox_blocked: cannot access {}; run outside the sandbox",
                path.display()
            ));
        }
        ApiError::DaemonUnavailable { log } => {
            terminal::eprintln(&format!(
                "error: daemon_unavailable: memoryd is unreachable (see log at {})",
                log.display()
            ));
        }
        ApiError::ClientOutdated { client, daemon } => {
            terminal::eprintln(&format!(
                "error: client_outdated: silt rpc v{client} is older than running memoryd rpc v{daemon}; upgrade silt"
            ));
        }
        ApiError::Remote { code, message, .. } => {
            terminal::eprintln(&format!("error: {code}: {message}"));
        }
        ApiError::Timeout { timeout } => {
            terminal::eprintln(&format!(
                "error: timeout: memoryd request timed out after {timeout:?}"
            ));
        }
        other => {
            terminal::eprintln(&format!("error: {other}"));
        }
    }
    ExitCode::FAILURE
}

/// Format a typed domain/store validation failure for CLI output.
pub fn format_validation_failure(failure: &ValidationFailure) -> String {
    match failure {
        ValidationFailure::Domain(err) => err.to_string(),
        ValidationFailure::ImmutableAttributeChanged => {
            "immutable memory attribute cannot be changed".to_string()
        }
        ValidationFailure::ProjectNotFound => "project not found".to_string(),
        ValidationFailure::OriginProjectNotFound => "origin project not found".to_string(),
        ValidationFailure::OriginProjectMismatch => {
            "origin project does not match memory project".to_string()
        }
        ValidationFailure::SupersedeTargetNotFound => "supersede target not found".to_string(),
        ValidationFailure::SupersedeScopeMismatch => {
            "supersede target scope or project does not match".to_string()
        }
        ValidationFailure::SupersedeTargetAlreadySuperseded => {
            "supersede target is already superseded".to_string()
        }
        ValidationFailure::SupersedeSelfReference => "memory cannot supersede itself".to_string(),
        ValidationFailure::UnexpectedExpectedVersion => {
            "expected_version is not allowed for this operation".to_string()
        }
        ValidationFailure::InvalidExpiryOverflow => "expiry timestamp overflow".to_string(),
    }
}

/// Render a supersede target snapshot (plus optional target title loaded via `open`).
pub fn print_supersede_snapshot(snap: &SupersedeTargetSnapshot, target_title: Option<&str>) {
    terminal::println("Pending supersede target:");
    terminal::println(&format!("  target_memory_id: {}", snap.memory_id));
    if let Some(title) = target_title {
        terminal::println(&format!(
            "  target_title:     {}",
            terminal::sanitize_inline(title)
        ));
    }
    terminal::println(&format!("  head_version_id:  {}", snap.head_version_id));
    let eff = snap
        .effective_version_id
        .as_ref()
        .map_or_else(|| "none".to_string(), ToString::to_string);
    let basis = snap
        .effective_basis
        .map_or("none", siltbed_core::model::EffectiveBasis::as_str);
    terminal::println(&format!("  effective:        {eff} ({basis})"));
    terminal::println(&format!(
        "  pinned:           {}",
        if snap.is_pinned { "yes" } else { "no" }
    ));
    if let Some(winner) = snap.superseded_by.as_ref() {
        terminal::println(&format!("  superseded_by:    {winner}"));
    }
}

/// Render full evidence summaries (with persisted gate denial reasons) for review/approve.
pub fn print_evidence_summaries(evidence: &[EvidenceSummary]) {
    if evidence.is_empty() {
        terminal::println("Evidence: none");
        return;
    }
    terminal::println("Evidence:");
    for ev in evidence {
        let event = ev
            .event_id
            .as_ref()
            .map_or_else(|| "none".to_string(), ToString::to_string);
        terminal::println(&format!(
            "  [{}] state={} event_id={event}",
            ev.ord,
            ev.source_state.as_str()
        ));
        if let Some(quote) = ev.quote.as_deref() {
            terminal::println("      quote:");
            terminal::print_block(quote);
        }
        if !ev.denial_reasons.is_empty() {
            let codes: Vec<&str> = ev.denial_reasons.iter().map(|r| r.as_str()).collect();
            terminal::println(&format!("      denial_reasons: {}", codes.join(", ")));
        }
    }
}

/// Render compact evidence briefs returned by `open`.
pub fn print_evidence_briefs(evidence: &[EvidenceBrief]) {
    if evidence.is_empty() {
        terminal::println("Evidence: none");
        return;
    }
    terminal::println("Evidence:");
    for ev in evidence {
        let event = ev
            .event_id
            .as_ref()
            .map_or_else(|| "none".to_string(), ToString::to_string);
        terminal::println(&format!(
            "  [{}] state={} event_id={event}",
            ev.ord,
            ev.source_state.as_str()
        ));
        if let Some(quote) = ev.quote.as_deref() {
            terminal::println("      quote:");
            terminal::print_block(quote);
        }
    }
}

/// Which version of a [`PendingReviewItem`] the caller is about to act on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewDisplayFocus {
    /// Approving the head proposal.
    Head,
    /// Reconfirming the currently effective version (which may be older than head).
    Effective,
    /// Displaying the full item during interactive review before the user picks an action.
    Interactive,
}

struct VersionSnapshotFields<'a> {
    version_id: &'a str,
    category: &'a str,
    stance: &'a str,
    recorded_at: i64,
    valid_from: Option<i64>,
    valid_to: Option<i64>,
    expires_at: Option<i64>,
    title: &'a str,
    body: &'a str,
    reason: &'a str,
    evidence: &'a [EvidenceSummary],
}

fn print_version_snapshot(fields: &VersionSnapshotFields<'_>) {
    terminal::println(&format!("Version ID:  {}", fields.version_id));
    terminal::println(&format!(
        "Meta:        category={} stance={}",
        fields.category, fields.stance
    ));
    terminal::println(&format!("Recorded:    {}", format_ts(fields.recorded_at)));
    terminal::println(&format!(
        "Valid from:  {}",
        format_opt_ts(fields.valid_from)
    ));
    terminal::println(&format!("Valid to:    {}", format_opt_ts(fields.valid_to)));
    terminal::println(&format!(
        "Expires at:  {}",
        format_opt_ts(fields.expires_at)
    ));
    terminal::println(&format!(
        "Title:       {}",
        terminal::sanitize_inline(fields.title)
    ));
    terminal::println("Body:");
    terminal::print_block(fields.body);
    terminal::println(&format!(
        "Reason:      {}",
        terminal::sanitize_inline(fields.reason)
    ));
    print_evidence_summaries(fields.evidence);
}

fn head_snapshot_fields(item: &PendingReviewItem) -> VersionSnapshotFields<'_> {
    VersionSnapshotFields {
        version_id: item.head_version_id.as_str(),
        category: item.head_category.as_str(),
        stance: item.head_stance.as_str(),
        recorded_at: item.head_recorded_at,
        valid_from: item.head_valid_from,
        valid_to: item.head_valid_to,
        expires_at: item.head_expires_at,
        title: &item.head_title,
        body: &item.head_body,
        reason: &item.head_reason,
        evidence: &item.head_evidence,
    }
}

fn effective_snapshot_fields(eff: &EffectiveVersionReviewInfo) -> VersionSnapshotFields<'_> {
    VersionSnapshotFields {
        version_id: eff.version_id.as_str(),
        category: eff.category.as_str(),
        stance: eff.stance.as_str(),
        recorded_at: eff.recorded_at,
        valid_from: eff.valid_from,
        valid_to: eff.valid_to,
        expires_at: eff.expires_at,
        title: &eff.title,
        body: &eff.body,
        reason: &eff.reason,
        evidence: &eff.evidence,
    }
}

fn print_pending_proposals(item: &PendingReviewItem, supersede_target_title: Option<&str>) {
    if let Some(arch) = item.pending_archive_proposal.as_ref() {
        let reason = arch.reason.as_deref().unwrap_or("(no reason)");
        terminal::println(&format!(
            "Pending archive proposal: version={} at={} reason={}",
            arch.version_id,
            format_ts(arch.recorded_at),
            terminal::sanitize_inline(reason)
        ));
    }

    if let Some(sup) = item.pending_supersede.as_ref() {
        print_supersede_snapshot(sup, supersede_target_title);
    }
}

/// Render the full details of a pending review item before interactive action or approval.
///
/// Shows every content-hash field (`category`, `stance`, `title`, `body`, `valid_from`, `valid_to`,
/// `expires_at`) plus `reason` and `evidence` for the version being approved, rendering absent
/// fields as `none`. When reconfirming an older effective version, renders that version first
/// under `Approving this version` and separates any newer head proposal underneath.
pub fn print_review_item_full(
    item: &PendingReviewItem,
    supersede_target_title: Option<&str>,
    focus: ReviewDisplayFocus,
) {
    terminal::println(&format!("Memory ID:   {}", item.memory_id));
    let scope = match item.project_id.as_ref() {
        Some(pid) => format!("{} (project {})", item.scope.as_str(), pid),
        None => item.scope.as_str().to_string(),
    };
    terminal::println(&format!(
        "Scope:       {scope} lifecycle={}",
        item.lifecycle.as_str()
    ));
    if let Some(tk) = item.topic_key.as_deref() {
        terminal::println(&format!("Topic key:   {tk}"));
    }
    let eff = item
        .effective_version_id
        .as_ref()
        .map_or_else(|| "none".to_string(), ToString::to_string);
    let basis = item
        .effective_basis
        .map_or("none", siltbed_core::model::EffectiveBasis::as_str);
    terminal::println(&format!(
        "State:       head={} ({}) effective={eff} ({basis}) pinned={}",
        item.head_version_id,
        item.head_state.as_str(),
        if item.pinned_at.is_some() {
            "yes"
        } else {
            "no"
        }
    ));

    let effective_only_interactive = focus == ReviewDisplayFocus::Interactive
        && !item.needs_approval
        && item.pending_supersede.is_none()
        && item.effective_evidence_stale
        && item.effective_detail.is_some();

    if (focus == ReviewDisplayFocus::Effective || effective_only_interactive)
        && let Some(eff_detail) = item.effective_detail.as_ref()
    {
        terminal::println("Approving this version:");
        if item.effective_evidence_stale {
            terminal::println(
                "Notice: effective version evidence became stale and needs reconfirmation.",
            );
        }
        print_version_snapshot(&effective_snapshot_fields(eff_detail));

        if eff_detail.version_id == item.head_version_id {
            print_pending_proposals(item, supersede_target_title);
        } else {
            terminal::blank_line();
            terminal::println("Newer proposal (not being approved):");
            print_version_snapshot(&head_snapshot_fields(item));
            print_pending_proposals(item, supersede_target_title);
        }
        return;
    }

    match focus {
        ReviewDisplayFocus::Head | ReviewDisplayFocus::Effective => {
            terminal::println("Approving this version:");
        }
        ReviewDisplayFocus::Interactive => {
            terminal::println("Head version:");
        }
    }
    print_version_snapshot(&head_snapshot_fields(item));
    print_pending_proposals(item, supersede_target_title);

    if item.effective_evidence_stale {
        terminal::println(
            "Notice: effective version evidence became stale and needs reconfirmation.",
        );
        if let Some(eff_detail) = item.effective_detail.as_ref()
            && eff_detail.version_id != item.head_version_id
        {
            terminal::blank_line();
            if focus == ReviewDisplayFocus::Head {
                terminal::println("Current effective version (not being approved):");
            } else {
                terminal::println("Effective version to reconfirm:");
            }
            print_version_snapshot(&effective_snapshot_fields(eff_detail));
        }
    }
}

/// Print a notice listing memories that remain superseded and were not auto-restored (§3.3).
pub fn print_superseded_notice(superseded: &[MemoryId]) {
    if superseded.is_empty() {
        return;
    }
    let ids: Vec<&str> = superseded.iter().map(MemoryId::as_str).collect();
    terminal::println(&format!(
        "Note: previously superseded memories are not auto-restored (use `silt restore <id>` if needed): {}",
        ids.join(", ")
    ));
}

pub fn print_approve_outcome(outcome: &ApproveOutcome) -> ExitCode {
    match outcome {
        ApproveOutcome::Approved {
            memory_id,
            version_id,
            superseded_memory_id,
            supersede_declined,
            ..
        } => {
            terminal::println(&format!(
                "Approved memory {memory_id} version {version_id}."
            ));
            if let Some(target) = superseded_memory_id {
                terminal::println(&format!("Superseded memory {target}."));
            } else if *supersede_declined {
                terminal::println("Pending supersede was declined.");
            }
            ExitCode::SUCCESS
        }
        ApproveOutcome::SupersedeConfirmationRequired(snap) => {
            terminal::eprintln(
                "error: supersede_confirmation_required: this version declares a pending supersede; choose whether to apply or decline it",
            );
            print_supersede_snapshot(snap, None);
            ExitCode::FAILURE
        }
        ApproveOutcome::SupersedeTargetChanged(snap) => {
            terminal::eprintln(
                "error: supersede_target_changed: the supersede target's effective version changed during review; re-inspect and try again",
            );
            print_supersede_snapshot(snap, None);
            ExitCode::FAILURE
        }
        ApproveOutcome::SupersedeConflict(snap) => {
            terminal::eprintln(
                "error: supersede_conflict: the supersede target was already superseded by another memory; you may approve only (decline supersede) instead",
            );
            print_supersede_snapshot(snap, None);
            ExitCode::FAILURE
        }
        ApproveOutcome::NotFound => {
            terminal::eprintln("error: not_found: memory or version not found");
            ExitCode::FAILURE
        }
        ApproveOutcome::NotHead { head_version_id } => {
            terminal::eprintln(&format!(
                "error: version_changed: version is no longer head (current head is {head_version_id}); re-inspect and try again"
            ));
            ExitCode::FAILURE
        }
        ApproveOutcome::ContentHashMismatch => {
            terminal::eprintln(
                "error: content_hash_mismatch: displayed content does not match the stored version; re-inspect and try again",
            );
            ExitCode::FAILURE
        }
        ApproveOutcome::RejectedPinned => {
            terminal::eprintln(
                "error: rejected_pinned: memory is pinned; run `silt unpin <memory_id>` before switching the effective version",
            );
            ExitCode::FAILURE
        }
        ApproveOutcome::RejectedArchived => {
            terminal::eprintln(
                "error: rejected_archived: memory is archived; run `silt restore <memory_id>` first",
            );
            ExitCode::FAILURE
        }
        ApproveOutcome::RejectedSuperseded => {
            terminal::eprintln(
                "error: rejected_superseded: memory is superseded; run `silt restore <memory_id>` first",
            );
            ExitCode::FAILURE
        }
        ApproveOutcome::RejectedPurged => {
            terminal::eprintln(
                "error: rejected_purged: memory matches a hard-deleted tombstone and cannot be approved",
            );
            ExitCode::FAILURE
        }
        ApproveOutcome::ValidationFailed(failure) => {
            terminal::eprintln(&format!(
                "error: validation_failed: {}",
                format_validation_failure(failure)
            ));
            ExitCode::FAILURE
        }
    }
}

pub fn print_dismiss_outcome(outcome: &DismissOutcome) -> ExitCode {
    match outcome {
        DismissOutcome::Dismissed {
            memory_id,
            version_id,
            superseded_memories,
            ..
        } => {
            terminal::println(&format!(
                "Dismissed memory {memory_id} version {version_id}."
            ));
            print_superseded_notice(superseded_memories);
            ExitCode::SUCCESS
        }
        DismissOutcome::NotFound => {
            terminal::eprintln("error: not_found: memory or version not found");
            ExitCode::FAILURE
        }
        DismissOutcome::NotHead { head_version_id } => {
            terminal::eprintln(&format!(
                "error: version_changed: version is no longer head (current head is {head_version_id})"
            ));
            ExitCode::FAILURE
        }
        DismissOutcome::NotProposed { head_state } => {
            terminal::eprintln(&format!(
                "error: not_proposed: head version is '{}', not 'proposed'",
                head_state.as_str()
            ));
            ExitCode::FAILURE
        }
        DismissOutcome::ValidationFailed(failure) => {
            terminal::eprintln(&format!(
                "error: validation_failed: {}",
                format_validation_failure(failure)
            ));
            ExitCode::FAILURE
        }
    }
}

pub fn print_batch_dismiss_outcome(outcome: &BatchDismissOutcome) -> ExitCode {
    match outcome {
        BatchDismissOutcome::Completed {
            dismissed_count,
            memory_ids,
            superseded_memories,
            ..
        } => {
            terminal::println(&format!(
                "Dismissed {dismissed_count} proposed memory version(s)."
            ));
            for id in memory_ids {
                terminal::println(&format!("  {id}"));
            }
            print_superseded_notice(superseded_memories);
            ExitCode::SUCCESS
        }
        BatchDismissOutcome::ValidationFailed(failure) => {
            terminal::eprintln(&format!(
                "error: validation_failed: {}",
                format_validation_failure(failure)
            ));
            ExitCode::FAILURE
        }
    }
}

pub fn print_revoke_outcome(outcome: &RevokeOutcome) -> ExitCode {
    match outcome {
        RevokeOutcome::Revoked {
            memory_id,
            revoked_version_id,
            new_head_state,
            superseded_memories,
            ..
        } => {
            terminal::println(&format!(
                "Revoked effective version {revoked_version_id} of memory {memory_id} (head state: {}).",
                new_head_state.as_str()
            ));
            print_superseded_notice(superseded_memories);
            ExitCode::SUCCESS
        }
        RevokeOutcome::NotFound => {
            terminal::eprintln("error: not_found: memory not found");
            ExitCode::FAILURE
        }
        RevokeOutcome::NoEffectiveVersion => {
            terminal::eprintln(
                "error: no_effective_version: memory has no active effective version to revoke",
            );
            ExitCode::FAILURE
        }
        RevokeOutcome::ValidationFailed(failure) => {
            terminal::eprintln(&format!(
                "error: validation_failed: {}",
                format_validation_failure(failure)
            ));
            ExitCode::FAILURE
        }
    }
}

pub fn print_archive_outcome(outcome: &ArchiveOutcome) -> ExitCode {
    match outcome {
        ArchiveOutcome::Archived {
            memory_id,
            superseded_memories,
            ..
        } => {
            terminal::println(&format!("Archived memory {memory_id}."));
            print_superseded_notice(superseded_memories);
            ExitCode::SUCCESS
        }
        ArchiveOutcome::ProposedArchive {
            memory_id,
            version_id,
            ..
        } => {
            terminal::println(&format!(
                "Recorded archive proposal for memory {memory_id} version {version_id}."
            ));
            ExitCode::SUCCESS
        }
        ArchiveOutcome::AlreadyProposed => {
            terminal::eprintln(
                "error: already_proposed: an open archive proposal already exists for this memory",
            );
            ExitCode::FAILURE
        }
        ArchiveOutcome::RejectedPinned => {
            terminal::eprintln(
                "error: rejected_pinned: memory is pinned; unpin it before archiving",
            );
            ExitCode::FAILURE
        }
        ArchiveOutcome::VersionRequired { head_version_id } => {
            terminal::eprintln(&format!(
                "error: version_required: expected_version is required (current head is {head_version_id})"
            ));
            ExitCode::FAILURE
        }
        ArchiveOutcome::VersionConflict { head_version_id } => {
            terminal::eprintln(&format!(
                "error: version_conflict: expected version does not match current head ({head_version_id})"
            ));
            ExitCode::FAILURE
        }
        ArchiveOutcome::AlreadyArchived => {
            terminal::eprintln("error: already_archived: memory is already archived");
            ExitCode::FAILURE
        }
        ArchiveOutcome::NotFound => {
            terminal::eprintln("error: not_found: memory not found");
            ExitCode::FAILURE
        }
        ArchiveOutcome::ValidationFailed(failure) => {
            terminal::eprintln(&format!(
                "error: validation_failed: {}",
                format_validation_failure(failure)
            ));
            ExitCode::FAILURE
        }
    }
}

pub fn print_restore_outcome(outcome: &RestoreOutcome) -> ExitCode {
    match outcome {
        RestoreOutcome::Restored { memory_id, .. } => {
            terminal::println(&format!("Restored memory {memory_id}."));
            ExitCode::SUCCESS
        }
        RestoreOutcome::TopicConflict {
            conflicting_memory_id,
            conflicting_head_version_id,
        } => {
            terminal::eprintln(&format!(
                "error: topic_conflict: topic_key is already used by active memory {conflicting_memory_id} (head {conflicting_head_version_id})"
            ));
            ExitCode::FAILURE
        }
        RestoreOutcome::NotArchivedOrSuperseded => {
            terminal::eprintln(
                "error: not_archived_or_superseded: memory is neither archived nor superseded",
            );
            ExitCode::FAILURE
        }
        RestoreOutcome::NotFound => {
            terminal::eprintln("error: not_found: memory not found");
            ExitCode::FAILURE
        }
        RestoreOutcome::ValidationFailed(failure) => {
            terminal::eprintln(&format!(
                "error: validation_failed: {}",
                format_validation_failure(failure)
            ));
            ExitCode::FAILURE
        }
    }
}

pub fn print_pin_outcome(outcome: &PinOutcome) -> ExitCode {
    match outcome {
        PinOutcome::Pinned { memory_id, .. } => {
            terminal::println(&format!("Pinned memory {memory_id}."));
            ExitCode::SUCCESS
        }
        PinOutcome::NoEffectiveVersion => {
            terminal::eprintln(
                "error: no_effective_version: memory has no effective version; approve it before pinning",
            );
            ExitCode::FAILURE
        }
        PinOutcome::AlreadyPinned => {
            terminal::eprintln("error: already_pinned: memory is already pinned");
            ExitCode::FAILURE
        }
        PinOutcome::RejectedArchived => {
            terminal::eprintln(
                "error: rejected_archived: archived memory cannot be pinned; restore it first",
            );
            ExitCode::FAILURE
        }
        PinOutcome::RejectedSuperseded => {
            terminal::eprintln(
                "error: rejected_superseded: superseded memory cannot be pinned; restore it first",
            );
            ExitCode::FAILURE
        }
        PinOutcome::NotFound => {
            terminal::eprintln("error: not_found: memory not found");
            ExitCode::FAILURE
        }
        PinOutcome::ValidationFailed(failure) => {
            terminal::eprintln(&format!(
                "error: validation_failed: {}",
                format_validation_failure(failure)
            ));
            ExitCode::FAILURE
        }
    }
}

pub fn print_unpin_outcome(outcome: &UnpinOutcome) -> ExitCode {
    match outcome {
        UnpinOutcome::Unpinned { memory_id, .. } => {
            terminal::println(&format!("Unpinned memory {memory_id}."));
            ExitCode::SUCCESS
        }
        UnpinOutcome::NotPinned => {
            terminal::eprintln("error: not_pinned: memory is not pinned");
            ExitCode::FAILURE
        }
        UnpinOutcome::NotFound => {
            terminal::eprintln("error: not_found: memory not found");
            ExitCode::FAILURE
        }
        UnpinOutcome::ValidationFailed(failure) => {
            terminal::eprintln(&format!(
                "error: validation_failed: {}",
                format_validation_failure(failure)
            ));
            ExitCode::FAILURE
        }
    }
}

pub fn print_dismiss_archive_outcome(outcome: &DismissArchiveOutcome) -> ExitCode {
    match outcome {
        DismissArchiveOutcome::Dismissed { memory_id, .. } => {
            terminal::println(&format!(
                "Dismissed archive proposal for memory {memory_id}."
            ));
            ExitCode::SUCCESS
        }
        DismissArchiveOutcome::NoPendingArchiveProposal => {
            terminal::eprintln(
                "error: no_pending_archive_proposal: memory has no open archive proposal",
            );
            ExitCode::FAILURE
        }
        DismissArchiveOutcome::NotFound => {
            terminal::eprintln("error: not_found: memory not found");
            ExitCode::FAILURE
        }
        DismissArchiveOutcome::ValidationFailed(failure) => {
            terminal::eprintln(&format!(
                "error: validation_failed: {}",
                format_validation_failure(failure)
            ));
            ExitCode::FAILURE
        }
    }
}
