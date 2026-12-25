//! Interactive session-undo command (`silt undo-session <provider>:<session_id> [--reason ...]`,
//! `PHASE_1B_PLAN.md` §2.4).

use std::process::ExitCode;

use clap::Args;
use siltbed_core::api::undo::{
    HumanUndoSessionPlanRequest, HumanUndoSessionRequest, UndoAction, UndoPlan, UndoSessionOutcome,
    UndoSessionPlanOutcome, UndoSessionReport, UndoSkippedMemory,
};
use siltbed_core::paths::SiltbedPaths;

use crate::cli::format::{
    format_validation_failure, human_client, parse_session_spec, report_api_error,
};
use crate::cli::terminal;

#[derive(Debug, Args)]
pub struct UndoSessionArgs {
    /// Target session (`<provider>:<native_session_id>`).
    #[arg(value_name = "PROVIDER:SESSION")]
    pub session: String,

    /// Optional audit reason appended to `undo_session`.
    #[arg(long)]
    pub reason: Option<String>,
}

pub async fn run_undo_session(paths: &SiltbedPaths, args: UndoSessionArgs) -> ExitCode {
    if terminal::require_interactive().is_err() {
        return ExitCode::FAILURE;
    }

    let (provider, native_session_id) = match parse_session_spec(&args.session, "session") {
        Ok(parts) => parts,
        Err(msg) => {
            terminal::eprintln(&format!("error: {msg}"));
            return ExitCode::FAILURE;
        }
    };
    let provider = provider.to_string();
    let native_session_id = native_session_id.to_string();

    let client = human_client(paths);
    let plan_outcome = match client
        .undo_session_plan(&HumanUndoSessionPlanRequest {
            provider: provider.clone(),
            native_session_id: native_session_id.clone(),
        })
        .await
    {
        Ok(outcome) => outcome,
        Err(err) => return report_api_error(&err),
    };

    let mut plan = match plan_outcome {
        UndoSessionPlanOutcome::Planned(p) => p,
        UndoSessionPlanOutcome::NothingToUndo { skipped } => {
            terminal::println(&format!(
                "Nothing to undo for {provider}:{native_session_id}."
            ));
            print_skipped_memories(&skipped);
            return ExitCode::SUCCESS;
        }
        UndoSessionPlanOutcome::ValidationFailed(failure) => {
            terminal::eprintln(&format!(
                "error: validation_failed: {}",
                format_validation_failure(&failure)
            ));
            return ExitCode::FAILURE;
        }
    };

    loop {
        print_undo_plan(&plan);

        match terminal::confirm_yes("Apply this undo plan?") {
            Ok(true) => {}
            Ok(false) => {
                terminal::println("Cancelled (nothing was changed).");
                return ExitCode::FAILURE;
            }
            Err(err) => {
                terminal::eprintln(&format!("error: failed to read input: {err}"));
                return ExitCode::FAILURE;
            }
        }

        let exec_outcome = match client
            .undo_session(&HumanUndoSessionRequest {
                provider: provider.clone(),
                native_session_id: native_session_id.clone(),
                plan_token: plan.plan_token.clone(),
                reason: args.reason.clone(),
            })
            .await
        {
            Ok(outcome) => outcome,
            Err(err) => return report_api_error(&err),
        };

        match exec_outcome {
            UndoSessionOutcome::Undone(report) => {
                print_undo_report(&report);
                return ExitCode::SUCCESS;
            }
            UndoSessionOutcome::PlanChanged(updated_plan) => {
                terminal::blank_line();
                terminal::println(
                    "Undo plan changed before execution; review the updated plan and confirm again:",
                );
                plan = updated_plan;
            }
            UndoSessionOutcome::NothingToUndo { skipped } => {
                terminal::println(&format!(
                    "Nothing left to undo for {provider}:{native_session_id}."
                ));
                print_skipped_memories(&skipped);
                return ExitCode::SUCCESS;
            }
            UndoSessionOutcome::ValidationFailed(failure) => {
                terminal::eprintln(&format!(
                    "error: validation_failed: {}",
                    format_validation_failure(&failure)
                ));
                return ExitCode::FAILURE;
            }
        }
    }
}

fn print_undo_plan(plan: &UndoPlan) {
    terminal::println(&format!(
        "Undo preview for {}:{}:",
        plan.provider, plan.native_session_id
    ));
    terminal::println(&format!(
        "  memories_to_change={} untouched={} needs_approval={}",
        plan.memories.len(),
        plan.skipped.len(),
        plan.needs_approval_count
    ));

    if !plan.memories.is_empty() {
        terminal::println("  planned changes:");
        for item in &plan.memories {
            let approval_tag = if item.needs_approval {
                " [needs_approval]"
            } else {
                ""
            };
            let title = terminal::sanitize_inline(&item.title);
            let actions_desc: Vec<String> = item.actions.iter().map(format_undo_action).collect();
            terminal::println(&format!(
                "    {} [{}]{approval_tag}: {title}",
                item.memory_id,
                actions_desc.join(", ")
            ));
        }
    }

    if plan.needs_approval_count > 0 {
        terminal::println(&format!(
            "  note: {} compensating version(s) will be created as proposed and require re-approval in `silt review`",
            plan.needs_approval_count
        ));
    }

    print_skipped_memories(&plan.skipped);
}

fn print_skipped_memories(skipped: &[UndoSkippedMemory]) {
    if skipped.is_empty() {
        return;
    }
    terminal::println("  untouched memories:");
    for item in skipped {
        let title = terminal::sanitize_inline(&item.title);
        terminal::println(&format!(
            "    {} ({}): {title}",
            item.memory_id,
            item.reason.as_str()
        ));
    }
}

fn print_undo_report(report: &UndoSessionReport) {
    terminal::println(&format!(
        "Undo complete for {}:{}: revoked={} archived={} dismissed={} compensated={} restored={} untouched={}",
        report.provider,
        report.native_session_id,
        report.revoked_count,
        report.archived_count,
        report.dismissed_count,
        report.compensated_count,
        report.restored_count,
        report.skipped_count
    ));
    if report.needs_approval_count > 0 {
        terminal::println(&format!(
            "Next step: {} memory(ies) need re-approval in `silt review`.",
            report.needs_approval_count
        ));
    } else {
        terminal::println("No memories require re-approval in `silt review`.");
    }
}

fn format_undo_action(action: &UndoAction) -> String {
    match action {
        UndoAction::RevokeEffective { version_id } => format!("revoke_effective({version_id})"),
        UndoAction::Archive { .. } => "archive".to_string(),
        UndoAction::DismissHead { version_id } => format!("dismiss_head({version_id})"),
        UndoAction::WriteCompensatingVersion {
            source_version_id, ..
        } => format!("compensate_from({source_version_id})"),
        UndoAction::RestoreSuperseded { superseded_by, .. } => {
            format!("restore_superseded(was {superseded_by})")
        }
    }
}
