//! Project identity resolution, alias normalization, merge-chain traversal,
//! longest segment-prefix lookup, and unassigned-session backfilling (§3.8).

use std::collections::{BTreeSet, HashSet, VecDeque};

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use siltbed_core::ids::{EventId, ProjectId};
use siltbed_core::ingest::{
    ProjectAliasKind, iter_path_ancestor_prefixes, normalize_alias_path, parse_git_remote,
    path_matches_prefix, resolve_git_common_dir, truncate_chars,
};
use siltbed_core::model::ProjectKind;

use crate::memory::append_change_log;
use crate::truth::TruthStore;
use crate::{StoreError, parse_stored};

/// Maximum hop depth allowed when following `projects.merged_into` (§3.8).
pub const MAX_MERGE_CHAIN_DEPTH: usize = 16;

const MAX_PROJECT_NAME_CHARS: usize = 128;

/// Caller-supplied hints identifying a logical project (§3.8).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectIdentity {
    pub name: Option<String>,
    pub git_remote: Option<String>,
    pub git_common_dir: Option<String>,
    pub t3_workspace: Option<String>,
    pub cwd: Option<String>,
}

/// An alias in `ProjectIdentity` that already belongs to a different project than the
/// highest-priority match (never auto-merged, §3.8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AliasConflict {
    pub kind: ProjectAliasKind,
    pub value: String,
    pub existing_project_id: ProjectId,
}

/// Summary returned when `ensure_project` resolves or creates a project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnsureProjectReport {
    pub project_id: ProjectId,
    pub kind: ProjectKind,
    pub created: bool,
    pub added_aliases: Vec<(ProjectAliasKind, String)>,
    pub conflicting_aliases: Vec<AliasConflict>,
    pub backfilled_sessions: usize,
    pub backfilled_event_ids: Vec<EventId>,
    pub commit_seq: Option<i64>,
}

/// Business outcome of `TruthStore::ensure_project`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnsureProjectOutcome {
    Resolved(EnsureProjectReport),
    /// All supplied aliases were empty, invalid, or rejected by secret redaction (zero writes).
    InvalidIdentity,
}

impl TruthStore {
    /// Resolve or create a logical project from `identity`, backfill missing non-conflicting
    /// aliases, follow `merged_into` (depth <= 16), and assign matching unassigned sessions (§3.8).
    pub fn ensure_project(
        &mut self,
        identity: &ProjectIdentity,
        now_ms: i64,
    ) -> Result<EnsureProjectOutcome, StoreError> {
        let normalized_aliases = self.normalize_and_filter_aliases(identity)?;
        if normalized_aliases.is_empty() {
            return Ok(EnsureProjectOutcome::InvalidIdentity);
        }
        let has_git_info = normalized_aliases.iter().any(|(kind, _)| {
            matches!(
                kind,
                ProjectAliasKind::GitRemote | ProjectAliasKind::GitCommonDir
            )
        });
        let derived_name =
            self.derive_project_name(identity.name.as_deref(), &normalized_aliases)?;

        let tx = self.write_tx()?;

        // 1. Lookup each normalized alias in strict priority order (§3.8).
        let mut alias_matches: Vec<(ProjectAliasKind, String, Option<String>)> =
            Vec::with_capacity(normalized_aliases.len());
        let mut chosen_project_id: Option<String> = None;

        for (kind, value) in normalized_aliases {
            let raw_pid: Option<String> = tx
                .query_row(
                    "SELECT project_id FROM project_aliases WHERE kind = ?1 AND value = ?2",
                    params![kind.as_str(), value],
                    |r| r.get(0),
                )
                .optional()?;
            let resolved_pid = match raw_pid {
                Some(pid) => Some(resolve_merged_project(&tx, &pid)?),
                None => None,
            };
            if chosen_project_id.is_none()
                && let Some(ref pid) = resolved_pid
            {
                chosen_project_id = Some(pid.clone());
            }
            alias_matches.push((kind, value, resolved_pid));
        }

        // 2. Create project if no alias matched; otherwise load canonical project's kind.
        let (project_id_str, project_kind, created) = if let Some(pid) = chosen_project_id {
            let kind = load_project_kind(&tx, &pid)?;
            (pid, kind, false)
        } else {
            let new_pid = ProjectId::new();
            let kind = if has_git_info {
                ProjectKind::Repo
            } else {
                ProjectKind::Dir
            };
            tx.execute(
                "INSERT INTO projects(id, name, kind, no_egress, allow_l1_sync, created_at)
                 VALUES (?1, ?2, ?3, 0, 0, ?4)",
                params![new_pid.as_str(), derived_name, kind.as_str(), now_ms],
            )?;
            (new_pid.as_str().to_string(), kind, true)
        };

        // 3. Insert missing non-conflicting aliases; list conflicts without modifying or merging.
        let mut added_aliases = Vec::new();
        let mut conflicting_aliases = Vec::new();
        let mut new_path_aliases: Vec<String> = Vec::new();

        for (kind, value, matched_pid) in alias_matches {
            match matched_pid {
                None => {
                    tx.execute(
                        "INSERT INTO project_aliases(kind, value, project_id) VALUES (?1, ?2, ?3)",
                        params![kind.as_str(), value, project_id_str],
                    )?;
                    if matches!(kind, ProjectAliasKind::Cwd | ProjectAliasKind::T3Workspace) {
                        new_path_aliases.push(value.clone());
                    }
                    added_aliases.push((kind, value));
                }
                Some(existing_pid) if existing_pid == project_id_str => {}
                Some(existing_pid) => {
                    conflicting_aliases.push(AliasConflict {
                        kind,
                        value,
                        existing_project_id: ProjectId::from_raw(existing_pid),
                    });
                }
            }
        }

        // 4. Backfill unassigned sessions matching newly added `cwd` / `t3_workspace` aliases.
        let (backfilled_sessions, backfilled_event_ids, commit_seq) = if new_path_aliases.is_empty()
        {
            (0, Vec::new(), None)
        } else {
            backfill_unassigned_sessions(&tx, &new_path_aliases)?
        };

        if created || !added_aliases.is_empty() || backfilled_sessions > 0 {
            tx.commit()?;
        }

        Ok(EnsureProjectOutcome::Resolved(EnsureProjectReport {
            project_id: ProjectId::from_raw(project_id_str),
            kind: project_kind,
            created,
            added_aliases,
            conflicting_aliases,
            backfilled_sessions,
            backfilled_event_ids,
            commit_seq,
        }))
    }

    /// Resolve a filesystem path (`cwd` or `t3_workspace`) to the canonical project whose
    /// `cwd` or `t3_workspace` alias is the longest segment-aligned prefix of `path` (§3.8).
    pub fn resolve_project_by_path(&self, path: &str) -> Result<Option<ProjectId>, StoreError> {
        if path.contains('\0') || self.redact_text(path)?.redaction_count() > 0 {
            return Ok(None);
        }
        let Some(norm) = normalize_alias_path(path) else {
            return Ok(None);
        };
        if self.redact_text(&norm)?.redaction_count() > 0 {
            return Ok(None);
        }
        resolve_project_by_normalized_path(self.connection(), &norm)
    }

    fn normalize_and_filter_aliases(
        &self,
        identity: &ProjectIdentity,
    ) -> Result<Vec<(ProjectAliasKind, String)>, StoreError> {
        // Resolve and redact-check `cwd` first (both raw and normalized, §3.8 / M2A-07)
        // so relative `git_common_dir` can use it as its lexical base (M2A-10).
        let valid_abs_cwd = self.normalize_and_check_abs_path(identity.cwd.as_deref())?;
        let valid_t3_workspace =
            self.normalize_and_check_abs_path(identity.t3_workspace.as_deref())?;
        let valid_git_common_dir = self.normalize_and_check_git_common_dir(
            identity.git_common_dir.as_deref(),
            valid_abs_cwd.as_deref(),
        )?;
        let valid_git_remote =
            self.normalize_and_check_git_remote(identity.git_remote.as_deref())?;

        let mut out = Vec::with_capacity(4);
        if let Some(v) = valid_git_remote {
            out.push((ProjectAliasKind::GitRemote, v));
        }
        if let Some(v) = valid_git_common_dir {
            out.push((ProjectAliasKind::GitCommonDir, v));
        }
        if let Some(v) = valid_t3_workspace {
            out.push((ProjectAliasKind::T3Workspace, v));
        }
        if let Some(v) = valid_abs_cwd {
            out.push((ProjectAliasKind::Cwd, v));
        }
        Ok(out)
    }

    fn normalize_and_check_abs_path(
        &self,
        raw: Option<&str>,
    ) -> Result<Option<String>, StoreError> {
        let Some(raw) = raw else {
            return Ok(None);
        };
        if raw.contains('\0') || self.redact_text(raw)?.redaction_count() > 0 {
            return Ok(None);
        }
        let Some(norm) = normalize_alias_path(raw) else {
            return Ok(None);
        };
        if self.redact_text(&norm)?.redaction_count() > 0 {
            return Ok(None);
        }
        Ok(Some(norm))
    }

    fn normalize_and_check_git_common_dir(
        &self,
        raw: Option<&str>,
        abs_cwd: Option<&str>,
    ) -> Result<Option<String>, StoreError> {
        let Some(raw) = raw else {
            return Ok(None);
        };
        if raw.contains('\0') || self.redact_text(raw)?.redaction_count() > 0 {
            return Ok(None);
        }
        let Some(resolved) = resolve_git_common_dir(raw, abs_cwd) else {
            return Ok(None);
        };
        if self.redact_text(&resolved)?.redaction_count() > 0 {
            return Ok(None);
        }
        Ok(Some(resolved))
    }

    fn normalize_and_check_git_remote(
        &self,
        raw: Option<&str>,
    ) -> Result<Option<String>, StoreError> {
        let Some(raw) = raw else {
            return Ok(None);
        };
        if raw.contains('\0') {
            return Ok(None);
        }
        let Some(parsed) = parse_git_remote(raw) else {
            return Ok(None);
        };
        if self
            .redact_text(&parsed.without_userinfo)?
            .redaction_count()
            > 0
            || self.redact_text(&parsed.normalized)?.redaction_count() > 0
        {
            return Ok(None);
        }
        Ok(Some(parsed.normalized))
    }

    fn derive_project_name(
        &self,
        explicit_name: Option<&str>,
        aliases: &[(ProjectAliasKind, String)],
    ) -> Result<String, StoreError> {
        if let Some(raw) = explicit_name
            && !raw.chars().any(char::is_control)
        {
            let redacted = self.redact_text(raw)?.text;
            let trimmed = redacted.trim();
            if !trimmed.is_empty() {
                return Ok(truncate_chars(trimmed, MAX_PROJECT_NAME_CHARS));
            }
        }

        for (kind, value) in aliases {
            let candidate = match kind {
                ProjectAliasKind::GitRemote => value.rsplit('/').next(),
                ProjectAliasKind::GitCommonDir => {
                    let mut segs = value.rsplit('/').filter(|s| !s.is_empty());
                    match segs.next() {
                        Some(".git") => segs.next(),
                        other => other,
                    }
                }
                ProjectAliasKind::T3Workspace | ProjectAliasKind::Cwd => {
                    value.rsplit('/').find(|s| !s.is_empty())
                }
            };
            if let Some(cand) = candidate
                && !cand.trim().is_empty()
                && self.redact_text(cand)?.redaction_count() == 0
            {
                return Ok(truncate_chars(cand.trim(), MAX_PROJECT_NAME_CHARS));
            }
        }

        Ok("unnamed".to_string())
    }
}

/// Follow `projects.merged_into` to the canonical project ID (depth <= 16; cycle or
/// depth overflow returns `StoreError::CorruptData` per §3.8).
pub(crate) fn resolve_merged_project(
    conn: &Connection,
    start_project_id: &str,
) -> Result<String, StoreError> {
    let mut current = start_project_id.to_string();
    let mut visited: HashSet<String> = HashSet::new();
    visited.insert(current.clone());

    for _hop in 0..=MAX_MERGE_CHAIN_DEPTH {
        let next: Option<Option<String>> = conn
            .query_row(
                "SELECT merged_into FROM projects WHERE id = ?1",
                params![current],
                |r| r.get(0),
            )
            .optional()?;
        let Some(merged_into) = next else {
            return Err(StoreError::CorruptData {
                context: "projects.merged_into_dangling",
            });
        };
        let Some(target) = merged_into else {
            return Ok(current);
        };
        if !visited.insert(target.clone()) {
            return Err(StoreError::CorruptData {
                context: "projects.merged_into_cycle",
            });
        }
        current = target;
    }

    Err(StoreError::CorruptData {
        context: "projects.merged_into_depth",
    })
}

/// Collect `canonical_id` and every project transitively merged into it (up to
/// `MAX_MERGE_CHAIN_DEPTH`), using the partial `ix_projects_merged_into` index.
pub(crate) fn collect_project_merge_group(
    conn: &Connection,
    canonical_id: &str,
) -> Result<BTreeSet<String>, StoreError> {
    let mut group: BTreeSet<String> = BTreeSet::new();
    let mut queue: VecDeque<(String, usize)> = VecDeque::new();
    group.insert(canonical_id.to_string());
    queue.push_back((canonical_id.to_string(), 0));

    let mut stmt = conn.prepare_cached(
        "SELECT id FROM projects WHERE merged_into = ?1 AND merged_into IS NOT NULL",
    )?;
    while let Some((cur, depth)) = queue.pop_front() {
        let rows = stmt.query_map(params![cur], |r| r.get::<_, String>(0))?;
        for row in rows {
            let child = row?;
            if depth >= MAX_MERGE_CHAIN_DEPTH {
                return Err(StoreError::CorruptData {
                    context: "projects.merged_into_depth",
                });
            }
            if group.insert(child.clone()) {
                queue.push_back((child, depth + 1));
            }
        }
    }

    Ok(group)
}

/// Longest segment-aligned prefix lookup over `project_aliases(kind IN ('t3_workspace', 'cwd'))`
/// using O(depth) primary-key lookups with O(1) extra memory (zero table scans, §3.8 / M2A-11).
pub(crate) fn resolve_project_by_normalized_path(
    conn: &Connection,
    normalized_path: &str,
) -> Result<Option<ProjectId>, StoreError> {
    for prefix in iter_path_ancestor_prefixes(normalized_path) {
        // Tie-break equal-length prefix by priority: `t3_workspace` before `cwd`.
        for kind in [ProjectAliasKind::T3Workspace, ProjectAliasKind::Cwd] {
            let raw_pid: Option<String> = conn
                .query_row(
                    "SELECT project_id FROM project_aliases WHERE kind = ?1 AND value = ?2",
                    params![kind.as_str(), prefix],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(pid) = raw_pid {
                let canonical = resolve_merged_project(conn, &pid)?;
                return Ok(Some(ProjectId::from_raw(canonical)));
            }
        }
    }
    Ok(None)
}

fn load_project_kind(conn: &Connection, project_id: &str) -> Result<ProjectKind, StoreError> {
    let kind_s: String = conn.query_row(
        "SELECT kind FROM projects WHERE id = ?1",
        params![project_id],
        |r| r.get(0),
    )?;
    parse_stored::<ProjectKind>(&kind_s, "projects.kind")
}

/// Find unassigned sessions whose `cwd` matches any newly added path alias using
/// `ix_sessions_unassigned_cwd`, assign each to its longest matching project, and
/// append `change_log('event', eid, 'upsert')` for all events linked to those sessions (§3.8).
fn backfill_unassigned_sessions(
    tx: &Transaction<'_>,
    new_path_aliases: &[String],
) -> Result<(usize, Vec<EventId>, Option<i64>), StoreError> {
    let mut candidate_sessions: BTreeSet<(String, String)> = BTreeSet::new();

    for alias in new_path_aliases {
        collect_unassigned_sessions_for_prefix(tx, alias, &mut candidate_sessions)?;
    }

    let mut backfilled_sessions = 0usize;
    let mut affected_events: BTreeSet<String> = BTreeSet::new();

    for (session_id, sess_cwd) in candidate_sessions {
        let Some(norm_cwd) = normalize_alias_path(&sess_cwd) else {
            continue;
        };
        let Some(resolved_pid) = resolve_project_by_normalized_path(tx, &norm_cwd)? else {
            continue;
        };

        tx.execute(
            "UPDATE sessions SET project_id = ?1 WHERE id = ?2 AND project_id IS NULL",
            params![resolved_pid.as_str(), session_id],
        )?;
        backfilled_sessions += 1;

        let mut stmt = tx.prepare("SELECT event_id FROM session_events WHERE session_id = ?1")?;
        let rows = stmt.query_map(params![session_id], |r| r.get::<_, String>(0))?;
        for row in rows {
            affected_events.insert(row?);
        }
    }

    let mut commit_seq = None;
    let mut event_ids = Vec::with_capacity(affected_events.len());
    for eid in affected_events {
        commit_seq = Some(append_change_log(tx, "event", &eid, "upsert")?);
        event_ids.push(EventId::from_raw(eid));
    }

    Ok((backfilled_sessions, event_ids, commit_seq))
}

/// The index is named because the planner otherwise prefers `ix_sessions_project` and reads every
/// unassigned session.
pub(crate) const UNASSIGNED_SESSIONS_BY_CWD_SQL: &str = "
    SELECT id, cwd FROM sessions INDEXED BY ix_sessions_unassigned_cwd
    WHERE project_id IS NULL AND cwd IS NOT NULL AND cwd >= ?1 AND cwd < ?2";

fn collect_unassigned_sessions_for_prefix(
    tx: &Transaction<'_>,
    alias_path: &str,
    out: &mut BTreeSet<(String, String)>,
) -> Result<(), StoreError> {
    // The path itself, then everything below it ('0' is the character after '/').
    let base = alias_path.trim_end_matches('/');
    let ranges = [
        (alias_path.to_string(), format!("{alias_path}\0")),
        (format!("{base}/"), format!("{base}0")),
    ];
    let mut stmt = tx.prepare_cached(UNASSIGNED_SESSIONS_BY_CWD_SQL)?;
    for (from, to) in ranges {
        let rows = stmt.query_map(params![from, to], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (sid, cwd) = row?;
            if path_matches_prefix(&cwd, alias_path) {
                out.insert((sid, cwd));
            }
        }
    }
    Ok(())
}
