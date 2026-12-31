//! Phase 3 D4 operations on [`SiltbedApp`]: hard delete, undo session, backup, scan, and
//! maintenance overview (`docs/PHASE_3_PLAN.md` §19).
//!
//! Security & concurrency invariants:
//! - Hard delete (`purge`) requires a fresh [`crate::gate::CriticalPermit`] AND a scoped
//!   [`PurgeGuard`]; undo session and backup require [`crate::gate::MutatePermit`]; scan uses
//!   [`crate::gate::TightenPermit`]. Omitting verification fails to compile.
//! - [`PurgeGuard`] sets `purge_in_progress = true` atomically and clears it unconditionally in
//!   `Drop` (normal return, error, task cancellation, or panic).
//! - While `purge_in_progress` is true, every `Mutate` and `Critical` operation is rejected both
//!   BEFORE prompting (in [`crate::gate::PresenceGate`] and method entry) and BEFORE sending (in
//!   [`crate::transport::RpcTransport`] and [`crate::silt_runner::SiltRunner`]). `Tighten`
//!   operations (including `trigger_scan`) proceed normally.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use siltbed_core::api::human::{HumanPurgePlanRequest, HumanPurgeRequest};
use siltbed_core::api::purge::{PurgeOutcome, PurgePlan, PurgePlanOutcome, PurgeTarget};
use siltbed_core::api::undo::{
    HumanUndoSessionPlanRequest, HumanUndoSessionRequest, UndoSessionOutcome,
    UndoSessionPlanOutcome,
};

use crate::app::SiltbedApp;
use crate::d4_types::{
    BackupResultView, MaintenanceActivityView, MaintenanceOverviewView, PurgeExecuteInput,
    PurgeExecuteOutcomeView, PurgePlanOutcomeView, PurgeResultView, PurgeTargetInput,
    ScanResultView, UndoSessionExecuteInput, UndoSessionOutcomeView, UndoSessionPlanInput,
    UndoSessionPlanOutcomeView, is_purge_plan_already_empty,
};
use crate::error::{AppError, AppErrorKind};
use crate::gate::{HardDeleteTargetKind, PromptAction, PromptSpec};
use crate::types::format_validation_failure_zh;

/// Scoped RAII guard proving that this task owns the active `purge_in_progress` slot.
///
/// Clears the flag unconditionally on `Drop` — on normal completion, error, future cancellation,
/// or panic (§19.3).
pub(crate) struct PurgeGuard {
    flag: Arc<AtomicBool>,
    _private: (),
}

impl PurgeGuard {
    pub(crate) fn try_acquire(flag: &Arc<AtomicBool>) -> Result<Self, AppError> {
        flag.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .map(|_| Self {
                flag: Arc::clone(flag),
                _private: (),
            })
            .map_err(|_| AppError::purge_in_progress())
    }
}

impl Drop for PurgeGuard {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::SeqCst);
    }
}

/// Scoped RAII guard for single-flight maintenance operations (`backup`, `scan`).
pub(crate) struct AtomicFlagGuard {
    flag: Arc<AtomicBool>,
}

impl AtomicFlagGuard {
    pub(crate) fn try_acquire(
        flag: &Arc<AtomicBool>,
        busy_error: fn() -> AppError,
    ) -> Result<Self, AppError> {
        flag.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .map(|_| Self {
                flag: Arc::clone(flag),
            })
            .map_err(|_| busy_error())
    }
}

impl Drop for AtomicFlagGuard {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::SeqCst);
    }
}

impl SiltbedApp {
    /// Returns `true` while a hard delete RPC is in flight.
    pub fn is_purge_in_progress(&self) -> bool {
        self.purge_in_progress.load(Ordering::SeqCst)
    }

    /// Report which long operations this client has in flight, without contacting the daemon.
    pub fn maintenance_activity(&self) -> MaintenanceActivityView {
        MaintenanceActivityView {
            purge: self.is_purge_in_progress(),
            backup: self.backup_in_progress.load(Ordering::SeqCst),
            scan: self.scan_in_progress.load(Ordering::SeqCst),
        }
    }

    pub(crate) fn ensure_no_purge_in_progress(&self) -> Result<(), AppError> {
        if self.purge_in_progress.load(Ordering::SeqCst) {
            Err(AppError::purge_in_progress())
        } else {
            Ok(())
        }
    }

    // -----------------------------------------------------------------------
    // Non-content maintenance overview (`POST /v1/human/maintenance`, §19.1, §19.2)
    // -----------------------------------------------------------------------

    /// Read backup list, quarantine entry names, and pending purge cleanup timestamp.
    /// Contains no memory/conversation content and never requires presence verification.
    pub async fn maintenance_overview(&self) -> Result<MaintenanceOverviewView, AppError> {
        let resp = self.transport.read_maintenance().await?;
        Ok(resp.into())
    }

    // -----------------------------------------------------------------------
    // Hard delete preview & execution (`POST /v1/human/purge_plan`, `/v1/human/purge`, §19.3)
    // -----------------------------------------------------------------------

    /// Preview a hard delete (`guarded_content_read`, §19.2, §19.3).
    pub async fn purge_plan(
        &self,
        input: PurgeTargetInput,
    ) -> Result<PurgePlanOutcomeView, AppError> {
        if input.id_str().trim().is_empty() {
            return Err(AppError::invalid_request("删除目标 ID 不能为空。"));
        }
        let target = input.to_wire();
        let req = HumanPurgePlanRequest {
            target: target.clone(),
        };
        self.guarded_content_read(|transport, permit| async move {
            let resp = transport.read_purge_plan(&permit, &req).await?;
            if matches!(target, PurgeTarget::Project(_))
                && matches!(resp.outcome, PurgePlanOutcome::Planned(_))
                && !resp.token_binds_project_names
            {
                return Err(AppError::invalid_request_code("daemon_update_required"));
            }
            Ok((PurgePlanOutcomeView::from_wire(&target, resp), permit))
        })
        .await
    }

    /// Execute a previewed hard delete (`Critical`, §19.3).
    ///
    /// Strict order:
    /// 1. Verify `confirm_word.trim() == "delete"` in Rust (case-sensitive; no prompt on mismatch).
    /// 2. Reject with `purge_in_progress` if another purge is already running (no prompt).
    /// 3. Re-read the plan inside `guarded_content_read`; reject `NotFound`, older daemon without
    ///    `token_binds_project_names` for project targets, mismatched `plan_token` (`PlanChanged`
    ///    with ZERO plan content), or `already_empty` before prompting.
    /// 4. Prompt fresh `Critical` presence verification using text generated by Rust from the
    ///    just-reread plan.
    /// 5. Acquire [`PurgeGuard`] and send `POST /v1/human/purge` with the exact same `plan_token`.
    pub async fn purge(
        &self,
        input: PurgeExecuteInput,
    ) -> Result<PurgeExecuteOutcomeView, AppError> {
        if input.target.id_str().trim().is_empty() {
            return Err(AppError::invalid_request("删除目标 ID 不能为空。"));
        }
        if input.plan_token.trim().is_empty() {
            return Err(AppError::invalid_request("删除计划令牌不能为空。"));
        }

        // Step 1: exact case-sensitive confirmation word check in Rust.
        if input.confirm_word.trim() != "delete" {
            return Err(AppError::invalid_request_code("confirm_word_mismatch"));
        }

        // Step 2: reject immediately if another purge is in progress (before prompting).
        self.ensure_no_purge_in_progress()?;

        // Step 3: re-read authoritative plan under `guarded_content_read`.
        let target = input.target.to_wire();
        let plan_req = HumanPurgePlanRequest {
            target: target.clone(),
        };
        let (fresh_outcome, token_binds_project_names) = self
            .guarded_content_read(|transport, permit| async move {
                let resp = transport.read_purge_plan(&permit, &plan_req).await?;
                Ok(((resp.outcome, resp.token_binds_project_names), permit))
            })
            .await?;

        let fresh_plan = match fresh_outcome {
            PurgePlanOutcome::NotFound => return Ok(PurgeExecuteOutcomeView::NotFound),
            PurgePlanOutcome::Planned(plan) => plan,
        };

        if matches!(target, PurgeTarget::Project(_)) && !token_binds_project_names {
            return Err(AppError::invalid_request_code("daemon_update_required"));
        }
        if fresh_plan.plan_token != input.plan_token {
            // Never leak fresh plan content on `PlanChanged` (§19.3).
            return Ok(PurgeExecuteOutcomeView::PlanChanged);
        }
        if is_purge_plan_already_empty(&target, &fresh_plan) {
            return Err(AppError::invalid_request_code("project_already_empty"));
        }

        // Step 4: fresh Critical presence verification with Rust-generated prompt from `fresh_plan`.
        let prompt = build_hard_delete_prompt(&target, &fresh_plan);
        let permit = self.gate.authorize_critical(prompt).await?;

        // Step 5: acquire scoped `PurgeGuard` right before sending (blocks all other Mutate /
        // Critical calls until any outcome, error, cancellation, or panic drops the guard).
        let purge_guard = PurgeGuard::try_acquire(&self.purge_in_progress)?;
        let exec_req = HumanPurgeRequest {
            target,
            plan_token: input.plan_token,
        };
        let resp = self
            .transport
            .send_purge(permit, &purge_guard, &exec_req)
            .await?;

        match resp.outcome {
            PurgeOutcome::Purged(report) => Ok(PurgeExecuteOutcomeView::Purged(Box::new(
                PurgeResultView::from_wire(report, resp.cleanup),
            ))),
            PurgeOutcome::PlanChanged(_) => Ok(PurgeExecuteOutcomeView::PlanChanged),
            PurgeOutcome::NotFound => Ok(PurgeExecuteOutcomeView::NotFound),
        }
    }

    // -----------------------------------------------------------------------
    // Undo session plan & execution (`POST /v1/human/undo_session_plan`, `/v1/human/undo_session`)
    // -----------------------------------------------------------------------

    /// Preview undoing memories written by a session (`guarded_content_read`, §19.2).
    pub async fn undo_session_plan(
        &self,
        input: UndoSessionPlanInput,
    ) -> Result<UndoSessionPlanOutcomeView, AppError> {
        if input.provider.trim().is_empty() || input.native_session_id.trim().is_empty() {
            return Err(AppError::invalid_request("来源与原生会话 ID 不能为空。"));
        }
        let req = HumanUndoSessionPlanRequest {
            provider: input.provider,
            native_session_id: input.native_session_id,
        };
        self.guarded_content_read(|transport, permit| async move {
            let outcome = transport.read_undo_session_plan(&permit, &req).await?;
            let view = match outcome {
                UndoSessionPlanOutcome::Planned(plan) => {
                    UndoSessionPlanOutcomeView::Planned(plan.into())
                }
                UndoSessionPlanOutcome::NothingToUndo { skipped } => {
                    UndoSessionPlanOutcomeView::NothingToUndo {
                        skipped: skipped.into_iter().map(Into::into).collect(),
                    }
                }
                UndoSessionPlanOutcome::ValidationFailed(failure) => {
                    return Err(AppError::new(
                        AppErrorKind::InvalidRequest,
                        format_validation_failure_zh(&failure),
                    ));
                }
            };
            Ok((view, permit))
        })
        .await
    }

    /// Execute a previewed session undo (`Mutate`, §19.2).
    ///
    /// Re-reads the plan inside `guarded_content_read` before prompting; returns `PlanChanged`
    /// (with zero plan content, no prompt) if the token changed or nothing remains to undo.
    pub async fn undo_session(
        &self,
        input: UndoSessionExecuteInput,
    ) -> Result<UndoSessionOutcomeView, AppError> {
        if input.provider.trim().is_empty()
            || input.native_session_id.trim().is_empty()
            || input.plan_token.trim().is_empty()
        {
            return Err(AppError::invalid_request(
                "来源、原生会话 ID 与撤销计划令牌不能为空。",
            ));
        }
        self.ensure_no_purge_in_progress()?;

        let plan_req = HumanUndoSessionPlanRequest {
            provider: input.provider.clone(),
            native_session_id: input.native_session_id.clone(),
        };
        let fresh_outcome = self
            .guarded_content_read(|transport, permit| async move {
                let outcome = transport.read_undo_session_plan(&permit, &plan_req).await?;
                Ok((outcome, permit))
            })
            .await?;

        let fresh_plan = match fresh_outcome {
            UndoSessionPlanOutcome::Planned(plan) => plan,
            UndoSessionPlanOutcome::NothingToUndo { .. } => {
                return Ok(UndoSessionOutcomeView::PlanChanged);
            }
            UndoSessionPlanOutcome::ValidationFailed(failure) => {
                return Err(AppError::new(
                    AppErrorKind::InvalidRequest,
                    format_validation_failure_zh(&failure),
                ));
            }
        };

        if fresh_plan.plan_token != input.plan_token {
            return Ok(UndoSessionOutcomeView::PlanChanged);
        }

        let permit = self
            .gate
            .authorize_mutate(PromptSpec::undo_session(
                fresh_plan.provider,
                fresh_plan.memories.len(),
            ))
            .await?;

        let exec_req = HumanUndoSessionRequest {
            provider: input.provider,
            native_session_id: input.native_session_id,
            plan_token: input.plan_token,
            reason: input.reason,
        };
        let outcome = self.transport.send_undo_session(permit, &exec_req).await?;
        match outcome {
            UndoSessionOutcome::Undone(report) => Ok(UndoSessionOutcomeView::Undone(report.into())),
            UndoSessionOutcome::PlanChanged(_) | UndoSessionOutcome::NothingToUndo { .. } => {
                Ok(UndoSessionOutcomeView::PlanChanged)
            }
            UndoSessionOutcome::ValidationFailed(failure) => Err(AppError::new(
                AppErrorKind::InvalidRequest,
                format_validation_failure_zh(&failure),
            )),
        }
    }

    // -----------------------------------------------------------------------
    // Backup & immediate scan (`POST /v1/human/backup`, `/v1/human/scan`, §19.2)
    // -----------------------------------------------------------------------

    /// Create a verified backup without rotating old backups (`Mutate`, single-flight, §19.2).
    pub async fn create_backup(&self) -> Result<BackupResultView, AppError> {
        self.ensure_no_purge_in_progress()?;
        let _busy =
            AtomicFlagGuard::try_acquire(&self.backup_in_progress, AppError::maintenance_busy)?;

        let permit = self
            .gate
            .authorize_mutate(PromptSpec::action_only(PromptAction::CreateBackup))
            .await?;

        let resp = self.transport.send_backup(permit).await?;
        Ok(resp.outcome.into())
    }

    /// Trigger an immediate collector scan and retry any pending purge cleanup (`Tighten`,
    /// single-flight, allowed during an active purge, §19.2).
    pub async fn trigger_scan(&self) -> Result<ScanResultView, AppError> {
        let _busy =
            AtomicFlagGuard::try_acquire(&self.scan_in_progress, AppError::maintenance_busy)?;

        let permit = self.gate.authorize_tighten();
        let report = self.transport.send_scan(permit).await?;
        Ok(report.into())
    }
}

fn build_hard_delete_prompt(target: &PurgeTarget, plan: &PurgePlan) -> PromptSpec {
    let (target_kind, target_label) = match target {
        PurgeTarget::Memory(id) => (
            HardDeleteTargetKind::Memory,
            plan.preview
                .deleted_memories
                .iter()
                .find(|m| m.memory_id == *id)
                .map(|m| m.title.clone()),
        ),
        PurgeTarget::Event(_) => (HardDeleteTargetKind::Event, None),
        PurgeTarget::Session(_) => (HardDeleteTargetKind::Session, None),
        PurgeTarget::Project(id) => (
            HardDeleteTargetKind::Project,
            plan.preview
                .projects
                .iter()
                .find(|p| p.project_id == *id)
                .map(|p| p.name.clone()),
        ),
    };
    PromptSpec::hard_delete(
        target_kind,
        target_label,
        plan.sessions_to_delete,
        plan.events_to_delete,
        plan.memories_to_delete,
    )
}
