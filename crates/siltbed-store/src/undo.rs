//! Session-level undo (`TruthStore::plan_undo_session` and `TruthStore::undo_session`,
//! `PHASE_1B_PLAN.md` §2.4).
//!
//! Preview and execution share the single authoritative `build_undo_plan` function.
//! All mutations execute inside one `IMMEDIATE` transaction after re-planning and
//! verifying `plan_token`.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use rusqlite::{Connection, OptionalExtension, Transaction, params};
pub use siltbed_core::api::undo::{
    UndoAction, UndoMemoryPlan, UndoMemoryResult, UndoPlan, UndoSessionOutcome,
    UndoSessionPlanOutcome, UndoSessionReport, UndoSkipReason, UndoSkippedMemory,
    compute_undo_plan_token,
};
use siltbed_core::hash::{DedupeHashInput, dedupe_hash};
use siltbed_core::ids::{MemoryId, VersionId};
use siltbed_core::model::{
    Category, DomainError, HeadState, Lifecycle, RefKind, Stance, validate_no_nul,
};

use crate::memory::{
    MemoryRow, MemoryVersionInsert, ReviewInsert, append_change_log, blob_to_hash32,
    find_active_by_topic, insert_memory_refs_rows, insert_memory_version_columns, insert_review,
    load_memory, load_version, revoke_effective_in_tx,
};
use crate::truth::{ReadSnapshotGuard, TruthStore};
use crate::types::ValidationFailure;
use crate::{StoreError, parse_stored};

/// Fixed audit reason prefix recorded by `undo-session` (`PHASE_1B_PLAN.md` §2.4).
pub const UNDO_SESSION_REASON_PREFIX: &str = "undo_session";

struct FullVersionRow {
    origin_project_id: Option<String>,
    category: Category,
    stance: Stance,
    title: String,
    body: String,
    author_kind: String,
    provider: Option<String>,
    native_session_id: Option<String>,
    git_branch: Option<String>,
    confidence: f64,
    valid_from: Option<i64>,
    valid_to: Option<i64>,
    expires_at: Option<i64>,
    redactor_version: i64,
    content_hash: [u8; 32],
}

enum ActiveMemoryPlan {
    Actions {
        actions: Vec<UndoAction>,
        needs_approval: bool,
        archives_memory: bool,
    },
    Skipped(UndoSkipReason),
}

impl TruthStore {
    /// Read-only dry-run plan for `undo-session`, sharing the exact same planning logic as
    /// [`TruthStore::undo_session`] (`PHASE_1B_PLAN.md` §2.4).
    pub fn plan_undo_session(
        &self,
        provider: &str,
        native_session_id: &str,
        now_ms: i64,
    ) -> Result<UndoSessionPlanOutcome, StoreError> {
        if let Err(failure) = validate_session_target(provider, native_session_id) {
            return Ok(UndoSessionPlanOutcome::ValidationFailed(failure));
        }

        let conn = self.connection();
        let _snap = ReadSnapshotGuard::begin(conn)?;
        build_undo_plan(conn, provider, native_session_id, now_ms)
    }

    /// Execute a planned `undo-session` atomically inside one `IMMEDIATE` transaction.
    ///
    /// Re-plans inside the write transaction and compares `plan_token`; any drift returns
    /// [`UndoSessionOutcome::PlanChanged`] with the updated plan and zero writes.
    pub fn undo_session(
        &mut self,
        provider: &str,
        native_session_id: &str,
        plan_token: &str,
        reason: Option<&str>,
        now_ms: i64,
    ) -> Result<UndoSessionOutcome, StoreError> {
        if let Err(failure) = validate_session_target(provider, native_session_id) {
            return Ok(UndoSessionOutcome::ValidationFailed(failure));
        }
        let redacted_reason = match self.validate_and_redact_optional_reason(reason)? {
            Ok(r) => r,
            Err(failure) => return Ok(UndoSessionOutcome::ValidationFailed(failure)),
        };
        let audit_reason = format_undo_reason(redacted_reason.as_deref());

        let tx = self.write_tx()?;
        let plan = match build_undo_plan(&tx, provider, native_session_id, now_ms)? {
            UndoSessionPlanOutcome::Planned(p) => p,
            UndoSessionPlanOutcome::NothingToUndo { skipped } => {
                return Ok(UndoSessionOutcome::NothingToUndo { skipped });
            }
            UndoSessionPlanOutcome::ValidationFailed(failure) => {
                return Ok(UndoSessionOutcome::ValidationFailed(failure));
            }
        };

        if plan.plan_token != plan_token {
            return Ok(UndoSessionOutcome::PlanChanged(plan));
        }

        let device_id: String =
            tx.query_row("SELECT value FROM meta WHERE key = 'device_id'", [], |r| {
                r.get(0)
            })?;

        let report = execute_undo_plan_tx(&tx, &plan, &audit_reason, &device_id, now_ms)?;
        // Mark the undone session permanently `blocked` for background reflection in the SAME
        // transaction so new messages in this session are never re-reflected (§10.8).
        if let Some(session_id) = tx
            .prepare_cached(
                "SELECT id FROM sessions WHERE provider = ?1 AND native_session_id = ?2",
            )?
            .query_row(params![provider, native_session_id], |r| {
                r.get::<_, String>(0)
            })
            .optional()?
        {
            let mut blocked = BTreeSet::new();
            blocked.insert(session_id);
            crate::reflect::mark_reflect_sessions_blocked_in_tx(&tx, &blocked, now_ms)?;
        }
        tx.commit()?;
        Ok(UndoSessionOutcome::Undone(report))
    }
}

fn validate_session_target(
    provider: &str,
    native_session_id: &str,
) -> Result<(), ValidationFailure> {
    validate_no_nul("provider", provider).map_err(ValidationFailure::Domain)?;
    validate_no_nul("native_session_id", native_session_id).map_err(ValidationFailure::Domain)?;
    if provider.is_empty() {
        return Err(ValidationFailure::Domain(DomainError::InvalidIdentifier {
            field: "provider",
        }));
    }
    if native_session_id.is_empty() {
        return Err(ValidationFailure::Domain(DomainError::InvalidIdentifier {
            field: "native_session_id",
        }));
    }
    Ok(())
}

fn format_undo_reason(user_reason: Option<&str>) -> String {
    match user_reason.map(str::trim).filter(|s| !s.is_empty()) {
        Some(extra) => format!("{UNDO_SESSION_REASON_PREFIX}: {extra}"),
        None => UNDO_SESSION_REASON_PREFIX.to_string(),
    }
}

/// Single authoritative planner shared by `plan_undo_session` and `undo_session`.
fn build_undo_plan(
    conn: &Connection,
    provider: &str,
    native_session_id: &str,
    now_ms: i64,
) -> Result<UndoSessionPlanOutcome, StoreError> {
    let session_versions = collect_session_versions(conn, provider, native_session_id)?;

    if session_versions.memory_ids.is_empty() {
        return Ok(UndoSessionPlanOutcome::NothingToUndo {
            skipped: Vec::new(),
        });
    }

    // Collect memories currently superseded by an agent-triggered `apply_supersede` from U.
    let restore_candidates = collect_restore_candidates(
        conn,
        &session_versions.u_memory_ids,
        &session_versions.u_set,
    )?;

    let mut ctx = UndoPlanContext {
        conn,
        provider,
        native_session_id,
        now_ms,
        session_memory_ids: &session_versions.memory_ids,
        u_set: &session_versions.u_set,
        background_memory_ids: &session_versions.background_memory_ids,
        restore_candidates: &restore_candidates,
        planned_by_id: BTreeMap::new(),
        skipped_by_id: BTreeMap::new(),
        will_be_archived: HashSet::new(),
    };

    plan_session_memories_first_pass(&mut ctx)?;
    plan_restore_candidates_second_pass(&mut ctx)?;

    let memories: Vec<UndoMemoryPlan> = ctx.planned_by_id.into_values().collect();
    let skipped: Vec<UndoSkippedMemory> = ctx.skipped_by_id.into_values().collect();

    if memories.is_empty() {
        return Ok(UndoSessionPlanOutcome::NothingToUndo { skipped });
    }

    let needs_approval_count = memories.iter().filter(|m| m.needs_approval).count();
    let mut plan = UndoPlan {
        plan_token: String::new(),
        provider: provider.to_string(),
        native_session_id: native_session_id.to_string(),
        memories,
        skipped,
        needs_approval_count,
    };
    plan.plan_token = compute_undo_plan_token(&plan);

    Ok(UndoSessionPlanOutcome::Planned(plan))
}

struct UndoPlanContext<'a> {
    conn: &'a Connection,
    provider: &'a str,
    native_session_id: &'a str,
    now_ms: i64,
    session_memory_ids: &'a BTreeSet<String>,
    u_set: &'a HashSet<String>,
    background_memory_ids: &'a HashSet<String>,
    restore_candidates: &'a BTreeMap<String, String>,
    planned_by_id: BTreeMap<String, UndoMemoryPlan>,
    skipped_by_id: BTreeMap<String, UndoSkippedMemory>,
    will_be_archived: HashSet<String>,
}

struct SessionVersions {
    memory_ids: BTreeSet<String>,
    u_set: HashSet<String>,
    u_memory_ids: BTreeSet<String>,
    background_memory_ids: HashSet<String>,
}

fn collect_session_versions(
    conn: &Connection,
    provider: &str,
    native_session_id: &str,
) -> Result<SessionVersions, StoreError> {
    let mut memory_ids = BTreeSet::new();
    let mut u_set = HashSet::new();
    let mut u_memory_ids = BTreeSet::new();
    let mut background_memory_ids = HashSet::new();

    let mut stmt = conn.prepare(
        "SELECT mv.id, mv.memory_id, mv.author_kind,
                EXISTS (SELECT 1 FROM reflect_outputs ro WHERE ro.version_id = mv.id)
         FROM memory_versions mv
         WHERE mv.provider = ?1 AND mv.native_session_id = ?2
         ORDER BY mv.memory_id ASC, mv.id ASC",
    )?;
    let rows = stmt.query_map(params![provider, native_session_id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, bool>(3)?,
        ))
    })?;
    for row in rows {
        let (vid, mid, author_kind, is_bg) = row?;
        memory_ids.insert(mid.clone());
        if is_bg {
            background_memory_ids.insert(mid.clone());
        }
        if author_kind == "agent" && !is_version_human_confirmed(conn, &mid, &vid)? {
            u_set.insert(vid);
            u_memory_ids.insert(mid);
        }
    }
    Ok(SessionVersions {
        memory_ids,
        u_set,
        u_memory_ids,
        background_memory_ids,
    })
}

/// First pass: evaluate all memories touched by the session, identifying archives before
/// supersede restores so freed `topic_key`s can be reclaimed by restored targets.
fn plan_session_memories_first_pass(ctx: &mut UndoPlanContext<'_>) -> Result<(), StoreError> {
    for mid in ctx.session_memory_ids {
        let Some(mem) = load_memory(ctx.conn, mid)? else {
            return Err(StoreError::CorruptData {
                context: "memory_versions.memory_id",
            });
        };
        if mem.archived_at.is_some() {
            let title = load_version_title(ctx.conn, &mem.head_version_id)?;
            let bg = ctx.background_memory_ids.contains(&mem.id);
            ctx.skipped_by_id.insert(
                mem.id.clone(),
                make_skipped(ctx.conn, &mem, title, UndoSkipReason::AlreadyArchived, bg)?,
            );
            continue;
        }
        if mem.superseded_by.is_some() {
            plan_superseded_session_memory(ctx, &mem)?;
            continue;
        }

        match plan_active_memory_undo(
            ctx.conn,
            &mem,
            ctx.u_set,
            ctx.provider,
            ctx.native_session_id,
            ctx.now_ms,
        )? {
            ActiveMemoryPlan::Actions {
                actions,
                needs_approval,
                archives_memory,
            } => {
                if archives_memory {
                    ctx.will_be_archived.insert(mem.id.clone());
                }
                let title = load_version_title(ctx.conn, &mem.head_version_id)?;
                let bg = ctx.background_memory_ids.contains(&mem.id);
                ctx.planned_by_id.insert(
                    mem.id.clone(),
                    make_planned(ctx.conn, &mem, title, actions, needs_approval, bg)?,
                );
            }
            ActiveMemoryPlan::Skipped(reason) => {
                let title = load_version_title(ctx.conn, &mem.head_version_id)?;
                let bg = ctx.background_memory_ids.contains(&mem.id);
                ctx.skipped_by_id.insert(
                    mem.id.clone(),
                    make_skipped(ctx.conn, &mem, title, reason, bg)?,
                );
            }
        }
    }
    Ok(())
}

fn plan_superseded_session_memory(
    ctx: &mut UndoPlanContext<'_>,
    mem: &MemoryRow,
) -> Result<(), StoreError> {
    let Some(superseder_id) = ctx.restore_candidates.get(&mem.id) else {
        let title = load_version_title(ctx.conn, &mem.head_version_id)?;
        let bg = ctx.background_memory_ids.contains(&mem.id);
        ctx.skipped_by_id.insert(
            mem.id.clone(),
            make_skipped(ctx.conn, mem, title, UndoSkipReason::AlreadySuperseded, bg)?,
        );
        return Ok(());
    };

    // If this superseded chain member will itself be archived when unwound,
    // handle it now so it never needs to hold a `topic_key` while active.
    if let ActiveMemoryPlan::Actions {
        mut actions,
        needs_approval,
        archives_memory: true,
    } = plan_active_memory_undo(
        ctx.conn,
        mem,
        ctx.u_set,
        ctx.provider,
        ctx.native_session_id,
        ctx.now_ms,
    )? {
        let mut full_actions = vec![UndoAction::RestoreSuperseded {
            superseded_by: MemoryId::from_raw(superseder_id.clone()),
            head_version_id: VersionId::from_raw(mem.head_version_id.clone()),
        }];
        full_actions.append(&mut actions);
        let title = load_version_title(ctx.conn, &mem.head_version_id)?;
        let bg = ctx.background_memory_ids.contains(&mem.id);
        ctx.will_be_archived.insert(mem.id.clone());
        ctx.planned_by_id.insert(
            mem.id.clone(),
            make_planned(ctx.conn, mem, title, full_actions, needs_approval, bg)?,
        );
    }
    // Non-archive restore candidates are resolved in the second pass with topic checks.
    Ok(())
}

/// Second pass: resolve non-archive supersede restores in deterministic `memory_id` order,
/// tracking claimed `(scope, project_id, topic_key)` tuples to avoid unique-index conflicts.
fn plan_restore_candidates_second_pass(ctx: &mut UndoPlanContext<'_>) -> Result<(), StoreError> {
    let mut claimed_topics: BTreeSet<(&'static str, Option<String>, String)> = BTreeSet::new();
    for (target_id, superseder_id) in ctx.restore_candidates {
        if ctx.will_be_archived.contains(target_id) {
            continue;
        }
        let Some(target_mem) = load_memory(ctx.conn, target_id)? else {
            return Err(StoreError::CorruptData {
                context: "memories.superseded_by",
            });
        };

        let topic_conflict = if let Some(tk) = target_mem.topic_key.as_deref() {
            let active_conflict = find_active_by_topic(
                ctx.conn,
                target_mem.scope,
                target_mem.project_id.as_deref(),
                tk,
            )?
            .is_some_and(|holder| {
                holder.id != target_mem.id && !ctx.will_be_archived.contains(&holder.id)
            });
            let batch_conflict = claimed_topics.contains(&(
                target_mem.scope.as_str(),
                target_mem.project_id.clone(),
                tk.to_string(),
            ));
            active_conflict || batch_conflict
        } else {
            false
        };

        let title = load_version_title(ctx.conn, &target_mem.head_version_id)?;
        let bg = ctx.background_memory_ids.contains(&target_mem.id);
        if topic_conflict {
            ctx.skipped_by_id.insert(
                target_mem.id.clone(),
                make_skipped(
                    ctx.conn,
                    &target_mem,
                    title,
                    UndoSkipReason::TopicConflict,
                    bg,
                )?,
            );
            continue;
        }

        if let Some(tk) = target_mem.topic_key.as_deref() {
            claimed_topics.insert((
                target_mem.scope.as_str(),
                target_mem.project_id.clone(),
                tk.to_string(),
            ));
        }

        let mut actions = vec![UndoAction::RestoreSuperseded {
            superseded_by: MemoryId::from_raw(superseder_id.clone()),
            head_version_id: VersionId::from_raw(target_mem.head_version_id.clone()),
        }];
        let mut needs_approval = false;

        // If the restored memory itself also has versions from this session, undo them in the
        // same transaction so a second `undo-session` is guaranteed to be `NothingToUndo`.
        if ctx.session_memory_ids.contains(&target_mem.id)
            && let ActiveMemoryPlan::Actions {
                actions: extra,
                needs_approval: extra_na,
                ..
            } = plan_active_memory_undo(
                ctx.conn,
                &target_mem,
                ctx.u_set,
                ctx.provider,
                ctx.native_session_id,
                ctx.now_ms,
            )?
        {
            actions.extend(extra);
            needs_approval |= extra_na;
        }

        ctx.planned_by_id.insert(
            target_mem.id.clone(),
            make_planned(ctx.conn, &target_mem, title, actions, needs_approval, bg)?,
        );
    }
    Ok(())
}

fn collect_restore_candidates(
    conn: &Connection,
    u_memory_ids: &BTreeSet<String>,
    u_set: &HashSet<String>,
) -> Result<BTreeMap<String, String>, StoreError> {
    let mut out = BTreeMap::new();
    for superseder_id in u_memory_ids {
        let mut stmt = conn.prepare(
            "SELECT id, archived_at
             FROM memories
             WHERE superseded_by = ?1 AND superseded_by IS NOT NULL
             ORDER BY id ASC",
        )?;
        let rows = stmt.query_map(params![superseder_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?))
        })?;
        for row in rows {
            let (target_id, archived_at) = row?;
            if archived_at.is_some() {
                continue;
            }
            if is_superseded_by_agent_in_u(conn, superseder_id, &target_id, u_set)? {
                out.insert(target_id, superseder_id.clone());
            }
        }
    }
    Ok(out)
}

/// Returns `true` when the latest `apply_supersede` review on `superseder_id` targeting
/// `target_id` was triggered by `actor = 'agent'` on a version in `u_set`.
fn is_superseded_by_agent_in_u(
    conn: &Connection,
    superseder_id: &str,
    target_id: &str,
    u_set: &HashSet<String>,
) -> Result<bool, StoreError> {
    let latest: Option<(String, String)> = conn
        .query_row(
            "SELECT mr.version_id, mr.actor
             FROM memory_reviews mr
             JOIN memory_versions mv ON mv.id = mr.version_id
             WHERE mr.memory_id = ?1
               AND mr.action = 'apply_supersede'
               AND mv.supersedes_memory_id = ?2
             ORDER BY mr.seq DESC
             LIMIT 1",
            params![superseder_id, target_id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()?;

    Ok(matches!(latest, Some((vid, actor)) if actor == "agent" && u_set.contains(&vid)))
}

fn plan_active_memory_undo(
    conn: &Connection,
    mem: &MemoryRow,
    u_set: &HashSet<String>,
    provider: &str,
    native_session_id: &str,
    now_ms: i64,
) -> Result<ActiveMemoryPlan, StoreError> {
    let eff_in_u = mem
        .effective_version_id
        .as_deref()
        .is_some_and(|v| u_set.contains(v));
    let head_in_u = u_set.contains(&mem.head_version_id);

    if !eff_in_u && !head_in_u {
        let head_from_session =
            version_matches_session(conn, &mem.head_version_id, provider, native_session_id)?;
        let eff_from_session = match mem.effective_version_id.as_deref() {
            Some(eff_vid) => version_matches_session(conn, eff_vid, provider, native_session_id)?,
            None => false,
        };
        let reason = if head_from_session || eff_from_session {
            UndoSkipReason::HumanConfirmed
        } else {
            UndoSkipReason::LaterVersion
        };
        return Ok(ActiveMemoryPlan::Skipped(reason));
    }

    let mut actions = Vec::new();
    let mut head_state_after_revoke = mem.head_state;
    let mut has_effective_after_revoke = mem.effective_version_id.is_some();

    if eff_in_u && let Some(eff_vid) = mem.effective_version_id.as_deref() {
        actions.push(UndoAction::RevokeEffective {
            version_id: VersionId::from_raw(eff_vid.to_string()),
        });
        has_effective_after_revoke = false;
        if head_state_after_revoke == HeadState::Active {
            head_state_after_revoke = HeadState::Proposed;
        }
    }

    if !head_in_u {
        return Ok(ActiveMemoryPlan::Actions {
            actions,
            needs_approval: false,
            archives_memory: false,
        });
    }

    let ancestor_b = find_nearest_non_u_ancestor(conn, &mem.id, &mem.head_version_id, u_set)?;
    match (ancestor_b, has_effective_after_revoke) {
        (None, false) => {
            actions.push(UndoAction::Archive {
                head_version_id: VersionId::from_raw(mem.head_version_id.clone()),
            });
            Ok(ActiveMemoryPlan::Actions {
                actions,
                needs_approval: false,
                archives_memory: true,
            })
        }
        (_, true) => {
            if head_state_after_revoke == HeadState::Proposed {
                actions.push(UndoAction::DismissHead {
                    version_id: VersionId::from_raw(mem.head_version_id.clone()),
                });
            }
            if actions.is_empty() {
                Ok(ActiveMemoryPlan::Skipped(UndoSkipReason::AlreadyDismissed))
            } else {
                Ok(ActiveMemoryPlan::Actions {
                    actions,
                    needs_approval: false,
                    archives_memory: false,
                })
            }
        }
        (Some(b_vid), false) => {
            let b_ver = load_full_version(conn, &b_vid)?;
            let b_latest_human = latest_human_decision(conn, &mem.id, &b_vid)?;
            let b_rejected = matches!(b_latest_human.as_deref(), Some("dismiss" | "revoke"));
            let b_expired = b_ver.expires_at.is_some_and(|t| t <= now_ms)
                || b_ver.valid_to.is_some_and(|t| t <= now_ms);
            let should_compensate = !b_rejected && !b_expired;

            if head_state_after_revoke == HeadState::Proposed {
                actions.push(UndoAction::DismissHead {
                    version_id: VersionId::from_raw(mem.head_version_id.clone()),
                });
            }
            let mut needs_approval = false;
            if should_compensate {
                actions.push(UndoAction::WriteCompensatingVersion {
                    base_version_id: VersionId::from_raw(mem.head_version_id.clone()),
                    source_version_id: VersionId::from_raw(b_vid),
                });
                needs_approval = true;
            }

            if actions.is_empty() {
                Ok(ActiveMemoryPlan::Skipped(UndoSkipReason::AlreadyDismissed))
            } else {
                Ok(ActiveMemoryPlan::Actions {
                    actions,
                    needs_approval,
                    archives_memory: false,
                })
            }
        }
    }
}

#[derive(Default)]
struct UndoExecTallies {
    revoked: usize,
    archived: usize,
    dismissed: usize,
    compensated: usize,
    restored: usize,
    last_commit_seq: Option<i64>,
    results_by_id: BTreeMap<String, UndoMemoryResult>,
}

struct UndoExecEnv<'a> {
    target_provider: &'a str,
    target_session_id: &'a str,
    audit_reason: &'a str,
    device_id: &'a str,
    now_ms: i64,
}

fn execute_undo_plan_tx(
    tx: &Transaction<'_>,
    plan: &UndoPlan,
    audit_reason: &str,
    device_id: &str,
    now_ms: i64,
) -> Result<UndoSessionReport, StoreError> {
    let env = UndoExecEnv {
        target_provider: &plan.provider,
        target_session_id: &plan.native_session_id,
        audit_reason,
        device_id,
        now_ms,
    };
    let mut tallies = UndoExecTallies::default();

    // Phase 1: Execute all archiving items first so their `topic_key`s are freed before
    // superseded memories are restored.
    execute_phase_tx(tx, &env, &mut tallies, &plan.memories, |m| {
        m.actions
            .iter()
            .any(|a| matches!(a, UndoAction::Archive { .. }))
    })?;
    // Phase 2: Execute non-archive, non-restore items (revokes, dismisses, compensations).
    execute_phase_tx(tx, &env, &mut tallies, &plan.memories, |m| {
        !m.actions.iter().any(|a| {
            matches!(
                a,
                UndoAction::Archive { .. } | UndoAction::RestoreSuperseded { .. }
            )
        })
    })?;
    // Phase 3: Execute remaining restore items (optionally followed by revoke/dismiss/compensate).
    execute_phase_tx(tx, &env, &mut tallies, &plan.memories, |m| {
        m.actions
            .iter()
            .any(|a| matches!(a, UndoAction::RestoreSuperseded { .. }))
            && !m
                .actions
                .iter()
                .any(|a| matches!(a, UndoAction::Archive { .. }))
    })?;

    let results: Vec<UndoMemoryResult> = tallies.results_by_id.into_values().collect();
    let needs_approval_count = results.iter().filter(|r| r.needs_approval).count();

    Ok(UndoSessionReport {
        provider: plan.provider.clone(),
        native_session_id: plan.native_session_id.clone(),
        revoked_count: tallies.revoked,
        archived_count: tallies.archived,
        dismissed_count: tallies.dismissed,
        compensated_count: tallies.compensated,
        restored_count: tallies.restored,
        needs_approval_count,
        results,
        skipped_count: plan.skipped.len(),
        commit_seq: tallies.last_commit_seq,
    })
}

fn execute_phase_tx(
    tx: &Transaction<'_>,
    env: &UndoExecEnv<'_>,
    tallies: &mut UndoExecTallies,
    items: &[UndoMemoryPlan],
    predicate: impl Fn(&UndoMemoryPlan) -> bool,
) -> Result<(), StoreError> {
    for item in items.iter().filter(|m| predicate(m)) {
        let (res, seq) = execute_single_memory_tx(tx, item, env)?;
        for action in &res.actions {
            match action {
                UndoAction::RevokeEffective { .. } => tallies.revoked += 1,
                UndoAction::Archive { .. } => tallies.archived += 1,
                UndoAction::DismissHead { .. } => tallies.dismissed += 1,
                UndoAction::WriteCompensatingVersion { .. } => tallies.compensated += 1,
                UndoAction::RestoreSuperseded { .. } => tallies.restored += 1,
            }
        }
        tallies.last_commit_seq = Some(seq);
        tallies
            .results_by_id
            .insert(item.memory_id.as_str().to_string(), res);
    }
    Ok(())
}

fn execute_single_memory_tx(
    tx: &Transaction<'_>,
    item: &UndoMemoryPlan,
    env: &UndoExecEnv<'_>,
) -> Result<(UndoMemoryResult, i64), StoreError> {
    let Some(mut mem) = load_memory(tx, item.memory_id.as_str())? else {
        return Err(StoreError::CorruptData {
            context: "undo.memory_id",
        });
    };

    let will_archive = item
        .actions
        .iter()
        .any(|a| matches!(a, UndoAction::Archive { .. }));
    let will_compensate = item
        .actions
        .iter()
        .any(|a| matches!(a, UndoAction::WriteCompensatingVersion { .. }));
    let mut compensating_version_id = None;

    for action in &item.actions {
        match action {
            UndoAction::RestoreSuperseded {
                head_version_id, ..
            } => apply_restore_superseded_tx(tx, &mut mem, head_version_id, will_archive, env)?,
            UndoAction::RevokeEffective { version_id } => {
                apply_revoke_effective_tx(tx, &mut mem, version_id, env)?;
            }
            UndoAction::Archive { head_version_id } => {
                apply_archive_tx(tx, &mut mem, head_version_id, env)?;
            }
            UndoAction::DismissHead { version_id } => {
                apply_dismiss_head_tx(tx, &mut mem, version_id, will_compensate, env)?;
            }
            UndoAction::WriteCompensatingVersion {
                base_version_id,
                source_version_id,
            } => {
                let comp_vid = apply_compensating_version_tx(
                    tx,
                    &mut mem,
                    base_version_id,
                    source_version_id,
                    env,
                )?;
                compensating_version_id = Some(comp_vid);
            }
        }
    }

    let commit_seq = append_change_log(tx, "memory", &mem.id, "upsert")?;
    Ok((
        UndoMemoryResult {
            memory_id: item.memory_id.clone(),
            actions: item.actions.clone(),
            compensating_version_id,
            needs_approval: item.needs_approval,
            background: item.background,
        },
        commit_seq,
    ))
}

fn apply_restore_superseded_tx(
    tx: &Transaction<'_>,
    mem: &mut MemoryRow,
    head_version_id: &VersionId,
    will_archive: bool,
    env: &UndoExecEnv<'_>,
) -> Result<(), StoreError> {
    let Some(head_ver) = load_version(tx, head_version_id.as_str())? else {
        return Err(StoreError::CorruptData {
            context: "memories.head_version_id",
        });
    };
    // When archiving a chain member in the same step, defer clearing `superseded_by`
    // to the archive UPDATE so it never occupies `uq_memories_topic` while active.
    if !will_archive {
        tx.execute(
            "UPDATE memories SET superseded_by = NULL WHERE id = ?1",
            params![mem.id],
        )?;
        mem.superseded_by = None;
    }
    insert_review(
        tx,
        &ReviewInsert {
            memory_id: &mem.id,
            version_id: &head_ver.id,
            action: "restore",
            actor: "human",
            content_hash: &head_ver.content_hash,
            reason: Some(env.audit_reason),
            recorded_at: env.now_ms,
        },
    )
}

fn apply_revoke_effective_tx(
    tx: &Transaction<'_>,
    mem: &mut MemoryRow,
    version_id: &VersionId,
    env: &UndoExecEnv<'_>,
) -> Result<(), StoreError> {
    let Some(eff_ver) = load_version(tx, version_id.as_str())? else {
        return Err(StoreError::CorruptData {
            context: "memories.effective_version_id",
        });
    };
    let new_head_state = revoke_effective_in_tx(
        tx,
        mem,
        &eff_ver,
        "human",
        Some(env.audit_reason),
        env.now_ms,
    )?;
    mem.effective_version_id = None;
    mem.effective_basis = None;
    mem.pinned_at = None;
    mem.head_state = new_head_state;
    Ok(())
}

fn apply_archive_tx(
    tx: &Transaction<'_>,
    mem: &mut MemoryRow,
    head_version_id: &VersionId,
    env: &UndoExecEnv<'_>,
) -> Result<(), StoreError> {
    let Some(head_ver) = load_version(tx, head_version_id.as_str())? else {
        return Err(StoreError::CorruptData {
            context: "memories.head_version_id",
        });
    };
    tx.execute(
        "UPDATE memories SET archived_at = ?1, superseded_by = NULL WHERE id = ?2",
        params![env.now_ms, mem.id],
    )?;
    mem.archived_at = Some(env.now_ms);
    mem.superseded_by = None;
    insert_review(
        tx,
        &ReviewInsert {
            memory_id: &mem.id,
            version_id: &head_ver.id,
            action: "archive",
            actor: "human",
            content_hash: &head_ver.content_hash,
            reason: Some(env.audit_reason),
            recorded_at: env.now_ms,
        },
    )
}

fn apply_dismiss_head_tx(
    tx: &Transaction<'_>,
    mem: &mut MemoryRow,
    version_id: &VersionId,
    will_compensate: bool,
    env: &UndoExecEnv<'_>,
) -> Result<(), StoreError> {
    let Some(head_ver) = load_version(tx, version_id.as_str())? else {
        return Err(StoreError::CorruptData {
            context: "memories.head_version_id",
        });
    };
    if !will_compensate {
        tx.execute(
            "UPDATE memories SET head_state = 'dismissed' WHERE id = ?1",
            params![mem.id],
        )?;
        mem.head_state = HeadState::Dismissed;
    }
    insert_review(
        tx,
        &ReviewInsert {
            memory_id: &mem.id,
            version_id: &head_ver.id,
            action: "dismiss",
            actor: "human",
            content_hash: &head_ver.content_hash,
            reason: Some(env.audit_reason),
            recorded_at: env.now_ms,
        },
    )
}

fn apply_compensating_version_tx(
    tx: &Transaction<'_>,
    mem: &mut MemoryRow,
    base_version_id: &VersionId,
    source_version_id: &VersionId,
    env: &UndoExecEnv<'_>,
) -> Result<VersionId, StoreError> {
    let source = load_full_version(tx, source_version_id.as_str())?;
    if mem.lifecycle == Lifecycle::Handoff && source.expires_at.is_none() {
        return Err(StoreError::CorruptData {
            context: "memory_versions.expires_at",
        });
    }
    let source_refs = load_version_refs(tx, source_version_id.as_str())?;

    // If `source` was an agent-written version from the exact session being undone
    // (outside U only because a prior human confirmation wasn't copied to the new
    // proposed version), omit session attribution so repeating `undo-session` cannot
    // match the compensating version again.
    let same_undone_agent_session = source.author_kind == "agent"
        && source.provider.as_deref() == Some(env.target_provider)
        && source.native_session_id.as_deref() == Some(env.target_session_id);
    let (comp_provider, comp_session) = if same_undone_agent_session {
        (None, None)
    } else {
        (
            source.provider.as_deref(),
            source.native_session_id.as_deref(),
        )
    };

    let comp_dedupe = dedupe_hash(&DedupeHashInput {
        provider: comp_provider,
        native_session_id: comp_session,
        scope: mem.scope,
        project_id: mem.project_id.as_deref(),
        topic_key: mem.topic_key.as_deref(),
        memory_id: Some(&mem.id),
        base_version_id: Some(base_version_id.as_str()),
        supersedes_memory_id: None,
        origin_project_id: source.origin_project_id.as_deref(),
        category: source.category,
        stance: source.stance,
        lifecycle: mem.lifecycle,
        title: &source.title,
        body: &source.body,
        quote: None,
        refs: &source_refs,
        valid_from: source.valid_from,
        valid_to: source.valid_to,
        requested_expires_at: source.expires_at,
    });

    let comp_vid = VersionId::new();
    insert_memory_version_columns(
        tx,
        &MemoryVersionInsert {
            id: comp_vid.as_str(),
            memory_id: &mem.id,
            base_version_id: Some(base_version_id.as_str()),
            supersedes_memory_id: None,
            origin_project_id: source.origin_project_id.as_deref(),
            category: source.category.as_str(),
            stance: source.stance.as_str(),
            title: &source.title,
            body: &source.body,
            reason: env.audit_reason,
            author_kind: &source.author_kind,
            provider: comp_provider,
            native_session_id: comp_session,
            git_branch: source.git_branch.as_deref(),
            device_id: env.device_id,
            confidence: source.confidence,
            valid_from: source.valid_from,
            valid_to: source.valid_to,
            expires_at: source.expires_at,
            recorded_at: env.now_ms,
            redactor_version: source.redactor_version,
            content_hash: &source.content_hash,
            dedupe_hash: &comp_dedupe,
        },
    )?;
    insert_memory_refs_rows(tx, &comp_vid, &source_refs)?;
    tx.execute(
        "UPDATE memories SET head_version_id = ?1, head_state = 'proposed' WHERE id = ?2",
        params![comp_vid.as_str(), mem.id],
    )?;
    mem.head_version_id = comp_vid.as_str().to_string();
    mem.head_state = HeadState::Proposed;
    Ok(comp_vid)
}

fn latest_human_decision(
    conn: &Connection,
    memory_id: &str,
    version_id: &str,
) -> Result<Option<String>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT action FROM memory_reviews
             WHERE memory_id = ?1 AND version_id = ?2
               AND actor = 'human'
               AND action IN ('approve', 'pin', 'revoke', 'dismiss')
             ORDER BY seq DESC
             LIMIT 1",
            params![memory_id, version_id],
            |r| r.get::<_, String>(0),
        )
        .optional()?)
}

fn is_version_human_confirmed(
    conn: &Connection,
    memory_id: &str,
    version_id: &str,
) -> Result<bool, StoreError> {
    let latest = latest_human_decision(conn, memory_id, version_id)?;
    Ok(matches!(latest.as_deref(), Some("approve" | "pin")))
}

fn version_matches_session(
    conn: &Connection,
    version_id: &str,
    provider: &str,
    native_session_id: &str,
) -> Result<bool, StoreError> {
    let found: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM memory_versions
             WHERE id = ?1 AND provider = ?2 AND native_session_id = ?3",
            params![version_id, provider, native_session_id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(found.is_some())
}

fn find_nearest_non_u_ancestor(
    conn: &Connection,
    memory_id: &str,
    start_version_id: &str,
    u_set: &HashSet<String>,
) -> Result<Option<String>, StoreError> {
    let mut visited = HashSet::new();
    let mut current = Some(start_version_id.to_string());
    while let Some(vid) = current {
        if !visited.insert(vid.clone()) {
            return Err(StoreError::CorruptData {
                context: "memory_versions.base_version_id",
            });
        }
        let row: Option<(String, Option<String>)> = conn
            .query_row(
                "SELECT memory_id, base_version_id FROM memory_versions WHERE id = ?1",
                params![vid],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
            )
            .optional()?;
        let Some((row_mid, base_vid)) = row else {
            return Err(StoreError::CorruptData {
                context: "memory_versions.base_version_id",
            });
        };
        if row_mid != memory_id {
            return Err(StoreError::CorruptData {
                context: "memory_versions.base_version_id",
            });
        }
        if !u_set.contains(&vid) {
            return Ok(Some(vid));
        }
        current = base_vid;
    }
    Ok(None)
}

fn load_version_title(conn: &Connection, version_id: &str) -> Result<String, StoreError> {
    let title: Option<String> = conn
        .query_row(
            "SELECT title FROM memory_versions WHERE id = ?1",
            params![version_id],
            |r| r.get(0),
        )
        .optional()?;
    title.ok_or(StoreError::CorruptData {
        context: "memory_versions.title",
    })
}

fn load_full_version(conn: &Connection, version_id: &str) -> Result<FullVersionRow, StoreError> {
    let raw = conn
        .query_row(
            "SELECT origin_project_id, category, stance, title, body, author_kind,
                    provider, native_session_id, git_branch, confidence,
                    valid_from, valid_to, expires_at, redactor_version, content_hash
             FROM memory_versions
             WHERE id = ?1",
            params![version_id],
            |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, Option<String>>(6)?,
                    r.get::<_, Option<String>>(7)?,
                    r.get::<_, Option<String>>(8)?,
                    r.get::<_, f64>(9)?,
                    r.get::<_, Option<i64>>(10)?,
                    r.get::<_, Option<i64>>(11)?,
                    r.get::<_, Option<i64>>(12)?,
                    r.get::<_, i64>(13)?,
                    r.get::<_, Vec<u8>>(14)?,
                ))
            },
        )
        .optional()?;

    let Some((
        origin_project_id,
        category_s,
        stance_s,
        title,
        body,
        author_kind,
        provider,
        native_session_id,
        git_branch,
        confidence,
        valid_from,
        valid_to,
        expires_at,
        redactor_version,
        hash_blob,
    )) = raw
    else {
        return Err(StoreError::CorruptData {
            context: "memory_versions.id",
        });
    };

    let category = parse_stored::<Category>(&category_s, "memory_versions.category")?;
    let stance = parse_stored::<Stance>(&stance_s, "memory_versions.stance")?;
    let content_hash = blob_to_hash32(&hash_blob, "memory_versions.content_hash")?;

    Ok(FullVersionRow {
        origin_project_id,
        category,
        stance,
        title,
        body,
        author_kind,
        provider,
        native_session_id,
        git_branch,
        confidence,
        valid_from,
        valid_to,
        expires_at,
        redactor_version,
        content_hash,
    })
}

fn load_version_refs(
    conn: &Connection,
    version_id: &str,
) -> Result<Vec<(RefKind, String)>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT kind, value FROM memory_refs
         WHERE version_id = ?1
         ORDER BY kind ASC, value ASC",
    )?;
    let rows = stmt.query_map(params![version_id], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })?;
    let mut refs = Vec::new();
    for row in rows {
        let (kind_s, value) = row?;
        let kind = parse_stored::<RefKind>(&kind_s, "memory_refs.kind")?;
        refs.push((kind, value));
    }
    Ok(refs)
}

fn latest_review_seq(conn: &Connection, memory_id: &str) -> Result<Option<i64>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT seq FROM memory_reviews
             WHERE memory_id = ?1
             ORDER BY seq DESC
             LIMIT 1",
            params![memory_id],
            |r| r.get::<_, i64>(0),
        )
        .optional()?)
}

fn make_planned(
    conn: &Connection,
    mem: &MemoryRow,
    title: String,
    actions: Vec<UndoAction>,
    needs_approval: bool,
    background: bool,
) -> Result<UndoMemoryPlan, StoreError> {
    let latest_review_seq = latest_review_seq(conn, &mem.id)?;
    Ok(UndoMemoryPlan {
        memory_id: MemoryId::from_raw(mem.id.clone()),
        title,
        head_version_id: VersionId::from_raw(mem.head_version_id.clone()),
        head_state: mem.head_state,
        effective_version_id: mem
            .effective_version_id
            .as_ref()
            .map(|v| VersionId::from_raw(v.clone())),
        effective_basis: mem.effective_basis,
        pinned_at: mem.pinned_at,
        archived_at: mem.archived_at,
        superseded_by: mem
            .superseded_by
            .as_ref()
            .map(|id| MemoryId::from_raw(id.clone())),
        latest_review_seq,
        actions,
        needs_approval,
        background,
    })
}

fn make_skipped(
    conn: &Connection,
    mem: &MemoryRow,
    title: String,
    reason: UndoSkipReason,
    background: bool,
) -> Result<UndoSkippedMemory, StoreError> {
    let latest_review_seq = latest_review_seq(conn, &mem.id)?;
    Ok(UndoSkippedMemory {
        memory_id: MemoryId::from_raw(mem.id.clone()),
        title,
        reason,
        head_version_id: VersionId::from_raw(mem.head_version_id.clone()),
        head_state: mem.head_state,
        effective_version_id: mem
            .effective_version_id
            .as_ref()
            .map(|v| VersionId::from_raw(v.clone())),
        effective_basis: mem.effective_basis,
        pinned_at: mem.pinned_at,
        archived_at: mem.archived_at,
        superseded_by: mem
            .superseded_by
            .as_ref()
            .map(|id| MemoryId::from_raw(id.clone())),
        latest_review_seq,
        background,
    })
}
