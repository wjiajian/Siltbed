//! Project identity resolution, alias normalization, merge-chain traversal,
//! longest segment-prefix lookup, and unassigned-session backfilling (§3.8).

use std::collections::hash_map::Entry;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use siltbed_core::ids::{EventId, ProjectId};
use siltbed_core::ingest::{
    ProjectAliasKind, encode_claude_project_path, iter_path_ancestor_prefixes,
    normalize_alias_path, parse_git_remote, path_matches_prefix, resolve_git_common_dir,
    truncate_chars,
};
use siltbed_core::model::ProjectKind;

use crate::memory::append_change_log;
use crate::truth::{ReadSnapshotGuard, TruthStore};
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

/// Index mapping Claude-encoded project directory names to their unique canonical project ID,
/// built from `cwd`, `t3_workspace`, and `git_common_dir` (trailing `/.git` stripped) aliases
/// after following `merged_into` (§2.3).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EncodedProjectIndex {
    /// `Some(pid)` when `dir` maps to exactly one canonical project; `None` when two or more
    /// distinct canonical projects encode to the same directory name.
    by_dir: HashMap<String, Option<ProjectId>>,
}

impl EncodedProjectIndex {
    /// Return the unique canonical project ID for `project_dir`, or `None` if unknown or ambiguous.
    pub fn get_unique(&self, project_dir: &str) -> Option<&ProjectId> {
        self.by_dir.get(project_dir)?.as_ref()
    }
}

enum AliasMatch {
    /// Matched an existing row of the same `(kind, value)`.
    Exact(String),
    /// Absent under its own kind, but matched the other path alias kind at the exact same path.
    Borrowed(String),
    None,
}

struct ProjectLookup {
    chosen_project_id: Option<String>,
    matched_by_prefix: bool,
    matched_by_borrow: bool,
    alias_matches: Vec<(ProjectAliasKind, String, AliasMatch)>,
    /// All raw and canonical project IDs matched by exact, borrowed, or ancestor-prefix lookup
    /// across every alias in the identity (used by remote egress authorization, §4.7).
    matched_egress_ids: BTreeSet<String>,
}

impl TruthStore {
    /// Read-only project lookup sharing the exact matching rules of [`Self::ensure_project`]
    /// (§3.13). Never creates projects or mutates aliases.
    pub fn find_project(
        &self,
        identity: &ProjectIdentity,
    ) -> Result<Option<ProjectId>, StoreError> {
        let conn = self.connection();
        let _snap = ReadSnapshotGuard::begin(conn)?;
        self.find_project_in_snapshot(identity)
    }

    /// Read-only project lookup inside an already-open read snapshot.
    pub(crate) fn find_project_in_snapshot(
        &self,
        identity: &ProjectIdentity,
    ) -> Result<Option<ProjectId>, StoreError> {
        let normalized_aliases = self.normalize_and_filter_aliases(identity)?;
        if normalized_aliases.is_empty() {
            return Ok(None);
        }
        let has_git_info = has_git_alias(&normalized_aliases);
        let lookup = lookup_project(self.connection(), normalized_aliases, has_git_info)?;
        Ok(lookup.chosen_project_id.map(ProjectId::from_raw))
    }

    /// Read-only project lookup returning every raw and canonical project ID matched by `identity`
    /// (exact, borrowed, and ancestor-prefix matches) inside an already-open read snapshot (§4.7).
    pub(crate) fn find_project_egress_ids_in_snapshot(
        &self,
        identity: &ProjectIdentity,
    ) -> Result<BTreeSet<String>, StoreError> {
        let normalized_aliases = self.normalize_and_filter_aliases(identity)?;
        if normalized_aliases.is_empty() {
            return Ok(BTreeSet::new());
        }
        let has_git_info = has_git_alias(&normalized_aliases);
        let lookup = lookup_project(self.connection(), normalized_aliases, has_git_info)?;
        Ok(lookup.matched_egress_ids)
    }

    /// Resolve or create a logical project from `identity`, backfill missing non-conflicting
    /// aliases, follow `merged_into` (depth <= 16), upgrade `dir` to `repo` when Git info arrives,
    /// and assign matching unassigned sessions (§3.8, §3.13).
    pub fn ensure_project(
        &mut self,
        identity: &ProjectIdentity,
        now_ms: i64,
    ) -> Result<EnsureProjectOutcome, StoreError> {
        let normalized_aliases = self.normalize_and_filter_aliases(identity)?;
        if normalized_aliases.is_empty() {
            return Ok(EnsureProjectOutcome::InvalidIdentity);
        }
        let has_git_info = has_git_alias(&normalized_aliases);
        let derived_name =
            self.derive_project_name(identity.name.as_deref(), &normalized_aliases)?;

        let tx = self.write_tx()?;

        // 1. Lookup using the exact same read logic as `find_project` (§3.13).
        let lookup = lookup_project(&tx, normalized_aliases, has_git_info)?;

        // §3.13: non-Git identity matched an ancestor `repo` by prefix — do NOT register the
        // subdirectory as a new alias; return the matched repo with zero writes.
        if lookup.matched_by_prefix
            && let Some(pid) = lookup.chosen_project_id
        {
            let kind = load_project_kind(&tx, &pid)?;
            tx.rollback()?;
            return Ok(EnsureProjectOutcome::Resolved(EnsureProjectReport {
                project_id: ProjectId::from_raw(pid),
                kind,
                created: false,
                added_aliases: Vec::new(),
                conflicting_aliases: Vec::new(),
                backfilled_sessions: 0,
                backfilled_event_ids: Vec::new(),
                commit_seq: None,
            }));
        }

        // 2. Create project if nothing matched; upgrade `dir` -> `repo` when Git info arrives.
        let mut promoted_to_repo = false;
        let (project_id_str, project_kind, created) = if let Some(pid) = lookup.chosen_project_id {
            let mut kind = load_project_kind(&tx, &pid)?;
            if has_git_info && kind == ProjectKind::Dir {
                tx.execute(
                    "UPDATE projects SET kind = 'repo' WHERE id = ?1 AND kind = 'dir'",
                    params![pid],
                )?;
                kind = ProjectKind::Repo;
                promoted_to_repo = true;
            }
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
        let (added_aliases, conflicting_aliases, new_path_aliases) = apply_alias_matches(
            &tx,
            &project_id_str,
            has_git_info,
            lookup.matched_by_borrow,
            lookup.alias_matches,
        )?;

        // 4. Backfill unassigned sessions matching path aliases (`repo`: prefix; `dir`: exact).
        // When a `dir` upgrades to `repo`, all existing path aliases of its merge group now
        // qualify for prefix matching too.
        let backfill_aliases = if promoted_to_repo {
            collect_project_group_path_aliases(&tx, &project_id_str)?
        } else {
            new_path_aliases
        };
        let (backfilled_sessions, backfilled_event_ids, commit_seq) = if backfill_aliases.is_empty()
        {
            (0, Vec::new(), None)
        } else {
            backfill_unassigned_sessions(&tx, &backfill_aliases, project_kind == ProjectKind::Repo)?
        };

        if created || promoted_to_repo || !added_aliases.is_empty() || backfilled_sessions > 0 {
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

    /// Build an index mapping Claude-encoded project directory names to their unique canonical
    /// project ID in a single read snapshot (§2.3). Shared with [`TruthStore::import_memory`] so
    /// discovery and write-time re-verification follow the exact same rules.
    pub fn encoded_project_index(&self) -> Result<EncodedProjectIndex, StoreError> {
        let conn = self.connection();
        let _snap = ReadSnapshotGuard::begin(conn)?;
        build_encoded_project_index_in_conn(conn)
    }

    /// Resolve a filesystem path (`cwd` or `t3_workspace`) to the canonical project matching
    /// exact path (`repo` or `dir`) or longest segment-aligned ancestor prefix (`repo` only,
    /// §3.8, §3.13).
    pub fn resolve_project_by_path(&self, path: &str) -> Result<Option<ProjectId>, StoreError> {
        if path.contains('\0') || self.redact_text(path)?.redaction_count() > 0 {
            return Ok(None);
        }
        let Some(norm) = normalize_alias_path(path) else {
            return Ok(None);
        };
        if norm == "/" || self.redact_text(&norm)?.redaction_count() > 0 {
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
        let raw_abs_cwd = self.normalize_and_check_abs_path(identity.cwd.as_deref())?;
        // §3.13: discard `/` as a project path alias.
        let valid_abs_cwd = raw_abs_cwd
            .as_deref()
            .filter(|p| *p != "/")
            .map(str::to_string);
        let valid_t3_workspace = self
            .normalize_and_check_abs_path(identity.t3_workspace.as_deref())?
            .filter(|p| p != "/");
        let valid_git_common_dir = self.normalize_and_check_git_common_dir(
            identity.git_common_dir.as_deref(),
            raw_abs_cwd.as_deref(),
        )?;
        let valid_git_remote =
            self.normalize_and_check_git_remote(identity.git_remote.as_deref())?;

        // §3.13: when `git_common_dir` ends with `/.git`, its parent directory is an implicit
        // `cwd` alias ranked after `git_common_dir` and before `t3_workspace` so worktrees and
        // the main checkout map to the same project.
        let implied_repo_root = match valid_git_common_dir.as_deref() {
            Some(dir) => match dir.strip_suffix("/.git") {
                Some(parent) if !parent.is_empty() => self
                    .normalize_and_check_abs_path(Some(parent))?
                    .filter(|p| p != "/"),
                _ => None,
            },
            None => None,
        };

        let mut out = Vec::with_capacity(5);
        if let Some(v) = valid_git_remote {
            out.push((ProjectAliasKind::GitRemote, v));
        }
        if let Some(v) = valid_git_common_dir {
            out.push((ProjectAliasKind::GitCommonDir, v));
        }
        if let Some(ref v) = implied_repo_root {
            out.push((ProjectAliasKind::Cwd, v.clone()));
        }
        if let Some(v) = valid_t3_workspace {
            out.push((ProjectAliasKind::T3Workspace, v));
        }
        if let Some(v) = valid_abs_cwd
            && implied_repo_root.as_deref() != Some(v.as_str())
        {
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

/// Build [`EncodedProjectIndex`] directly from `project_aliases` and `projects.merged_into`
/// inside the caller's active snapshot or transaction (§2.3).
pub(crate) fn build_encoded_project_index_in_conn(
    conn: &Connection,
) -> Result<EncodedProjectIndex, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT kind, value, project_id
         FROM project_aliases
         WHERE kind IN ('cwd', 't3_workspace', 'git_common_dir')",
    )?;
    let mut rows = stmt.query([])?;
    let mut by_dir: HashMap<String, Option<ProjectId>> = HashMap::new();
    while let Some(row) = rows.next()? {
        let kind_s: String = row.get(0)?;
        let value: String = row.get(1)?;
        let project_id: String = row.get(2)?;
        let kind = parse_stored::<ProjectAliasKind>(&kind_s, "project_aliases.kind")?;
        let raw_path = match kind {
            ProjectAliasKind::Cwd | ProjectAliasKind::T3Workspace => value.as_str(),
            ProjectAliasKind::GitCommonDir => value.strip_suffix("/.git").unwrap_or(value.as_str()),
            ProjectAliasKind::GitRemote => continue,
        };
        if raw_path.is_empty() {
            continue;
        }
        let final_id = resolve_merged_project(conn, &project_id)?;
        let encoded = encode_claude_project_path(raw_path);
        match by_dir.entry(encoded) {
            Entry::Vacant(slot) => {
                slot.insert(Some(ProjectId::from_raw(final_id)));
            }
            Entry::Occupied(mut slot) => {
                if let Some(existing) = slot.get()
                    && existing.as_str() != final_id
                {
                    slot.insert(None);
                }
            }
        }
    }
    Ok(EncodedProjectIndex { by_dir })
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

struct PathPrefixMatches {
    chosen: String,
    hits: Vec<(String, String)>,
}

/// Exact path match (`repo` or `dir`) or longest segment-aligned ancestor prefix match (`repo`
/// only) over `project_aliases(kind IN ('t3_workspace', 'cwd'))` using O(depth) primary-key
/// lookups with O(1) extra memory (zero table scans, §3.8 / §3.13 / M2A-11).
pub(crate) fn resolve_project_by_normalized_path(
    conn: &Connection,
    normalized_path: &str,
) -> Result<Option<ProjectId>, StoreError> {
    Ok(
        resolve_project_matches_by_normalized_path(conn, normalized_path)?
            .map(|m| ProjectId::from_raw(m.chosen)),
    )
}

/// Like [`resolve_project_by_normalized_path`], also returning every `(raw_project_id, canonical_id)`
/// matched at the winning prefix depth across both `t3_workspace` and `cwd` (§4.7).
fn resolve_project_matches_by_normalized_path(
    conn: &Connection,
    normalized_path: &str,
) -> Result<Option<PathPrefixMatches>, StoreError> {
    if normalized_path == "/" {
        return Ok(None);
    }
    for (depth, prefix) in iter_path_ancestor_prefixes(normalized_path).enumerate() {
        let is_exact = depth == 0;
        let mut hits: Vec<(String, String)> = Vec::new();
        // Tie-break equal-length prefix by priority: `t3_workspace` before `cwd`.
        for kind in [ProjectAliasKind::T3Workspace, ProjectAliasKind::Cwd] {
            let raw_pid: Option<String> = conn
                .prepare_cached(
                    "SELECT project_id FROM project_aliases WHERE kind = ?1 AND value = ?2",
                )?
                .query_row(params![kind.as_str(), prefix], |r| r.get(0))
                .optional()?;
            if let Some(pid) = raw_pid {
                let canonical = resolve_merged_project(conn, &pid)?;
                if is_exact || load_project_kind(conn, &canonical)? == ProjectKind::Repo {
                    hits.push((pid, canonical));
                }
            }
        }
        if !hits.is_empty() {
            let chosen = hits[0].1.clone();
            return Ok(Some(PathPrefixMatches { chosen, hits }));
        }
    }
    Ok(None)
}

fn has_git_alias(aliases: &[(ProjectAliasKind, String)]) -> bool {
    aliases.iter().any(|(kind, _)| {
        matches!(
            kind,
            ProjectAliasKind::GitRemote | ProjectAliasKind::GitCommonDir
        )
    })
}

const fn is_path_alias(kind: ProjectAliasKind) -> bool {
    matches!(kind, ProjectAliasKind::Cwd | ProjectAliasKind::T3Workspace)
}

const fn alternate_path_alias_kind(kind: ProjectAliasKind) -> Option<ProjectAliasKind> {
    match kind {
        ProjectAliasKind::Cwd => Some(ProjectAliasKind::T3Workspace),
        ProjectAliasKind::T3Workspace => Some(ProjectAliasKind::Cwd),
        ProjectAliasKind::GitRemote | ProjectAliasKind::GitCommonDir => None,
    }
}

type AppliedAliasMatches = (
    Vec<(ProjectAliasKind, String)>,
    Vec<AliasConflict>,
    Vec<String>,
);

/// Insert missing aliases (including own-kind aliases matched via the other path kind) onto
/// `project_id_str`, and record conflicts pointing elsewhere without inserting or merging.
fn apply_alias_matches(
    tx: &Transaction<'_>,
    project_id_str: &str,
    has_git_info: bool,
    matched_by_borrow: bool,
    alias_matches: Vec<(ProjectAliasKind, String, AliasMatch)>,
) -> Result<AppliedAliasMatches, StoreError> {
    let mut added_aliases = Vec::new();
    let mut conflicting_aliases = Vec::new();
    let mut new_path_aliases = Vec::new();

    for (kind, value, alias_match) in alias_matches {
        match alias_match {
            AliasMatch::Exact(existing_pid) if existing_pid == project_id_str => {}
            AliasMatch::Exact(existing_pid) => {
                conflicting_aliases.push(AliasConflict {
                    kind,
                    value,
                    existing_project_id: ProjectId::from_raw(existing_pid),
                });
            }
            AliasMatch::Borrowed(existing_pid) if existing_pid != project_id_str => {
                conflicting_aliases.push(AliasConflict {
                    kind,
                    value,
                    existing_project_id: ProjectId::from_raw(existing_pid),
                });
            }
            AliasMatch::None if matched_by_borrow && is_path_alias(kind) => {
                // Only backfill the borrowed path itself; unrelated paths in the identity
                // may belong to a different repository.
            }
            AliasMatch::None | AliasMatch::Borrowed(_) => {
                // Without Git info nothing says that a path inside another project's repository
                // is a repository of its own.
                if !has_git_info
                    && is_path_alias(kind)
                    && let Some(owner) = resolve_project_by_normalized_path(tx, &value)?
                    && owner.as_str() != project_id_str
                {
                    conflicting_aliases.push(AliasConflict {
                        kind,
                        value,
                        existing_project_id: owner,
                    });
                    continue;
                }
                tx.execute(
                    "INSERT INTO project_aliases(kind, value, project_id) VALUES (?1, ?2, ?3)",
                    params![kind.as_str(), value, project_id_str],
                )?;
                if is_path_alias(kind) {
                    new_path_aliases.push(value.clone());
                }
                added_aliases.push((kind, value));
            }
        }
    }

    Ok((added_aliases, conflicting_aliases, new_path_aliases))
}

fn collect_project_group_git_remotes(
    conn: &Connection,
    canonical_project_id: &str,
) -> Result<HashSet<String>, StoreError> {
    let group = collect_project_merge_group(conn, canonical_project_id)?;
    let mut remotes = HashSet::new();
    let mut stmt = conn.prepare_cached(
        "SELECT value FROM project_aliases
         WHERE project_id = ?1 AND kind = 'git_remote'",
    )?;
    for pid in group {
        let rows = stmt.query_map(params![pid], |r| r.get::<_, String>(0))?;
        for row in rows {
            remotes.insert(row?);
        }
    }
    Ok(remotes)
}

fn borrow_blocked_by_git_remote(
    conn: &Connection,
    identity_git_remote: Option<&str>,
    target_canonical_id: &str,
) -> Result<bool, StoreError> {
    let Some(remote) = identity_git_remote else {
        return Ok(false);
    };
    let target_remotes = collect_project_group_git_remotes(conn, target_canonical_id)?;
    Ok(!target_remotes.is_empty() && !target_remotes.contains(remote))
}

/// Shared read-only project lookup used by both [`TruthStore::find_project`] and
/// [`TruthStore::ensure_project`] (§3.13).
#[allow(clippy::too_many_lines)]
fn lookup_project(
    conn: &Connection,
    normalized_aliases: Vec<(ProjectAliasKind, String)>,
    has_git_info: bool,
) -> Result<ProjectLookup, StoreError> {
    let identity_git_remote = normalized_aliases
        .iter()
        .find_map(|(kind, value)| (*kind == ProjectAliasKind::GitRemote).then(|| value.clone()));
    let mut alias_matches: Vec<(ProjectAliasKind, String, AliasMatch)> =
        Vec::with_capacity(normalized_aliases.len());
    let mut chosen_exact: Option<String> = None;
    let mut chosen_borrowed: Option<String> = None;
    let mut matched_egress_ids: BTreeSet<String> = BTreeSet::new();

    let mut stmt = conn
        .prepare_cached("SELECT project_id FROM project_aliases WHERE kind = ?1 AND value = ?2")?;
    for (kind, value) in normalized_aliases {
        let own_raw: Option<String> = stmt
            .query_row(params![kind.as_str(), value], |r| r.get(0))
            .optional()?;
        let alias_match = if let Some(pid) = own_raw {
            let resolved = resolve_merged_project(conn, &pid)?;
            if chosen_exact.is_none() {
                chosen_exact = Some(resolved.clone());
            }
            matched_egress_ids.insert(pid.clone());
            matched_egress_ids.insert(resolved.clone());
            // If the alternate path alias kind also exists at this exact path (e.g. a merged
            // project still owning `t3_workspace` while the canonical project owns `cwd`),
            // include its raw and canonical IDs for egress checking too (§4.7).
            if let Some(other_kind) = alternate_path_alias_kind(kind)
                && let Some(other_pid) = stmt
                    .query_row(params![other_kind.as_str(), value], |r| {
                        r.get::<_, String>(0)
                    })
                    .optional()?
            {
                let other_resolved = resolve_merged_project(conn, &other_pid)?;
                if !borrow_blocked_by_git_remote(
                    conn,
                    identity_git_remote.as_deref(),
                    &other_resolved,
                )? {
                    matched_egress_ids.insert(other_pid);
                    matched_egress_ids.insert(other_resolved);
                }
            }
            AliasMatch::Exact(resolved)
        } else if let Some(other_kind) = alternate_path_alias_kind(kind)
            && let Some(pid) = stmt
                .query_row(params![other_kind.as_str(), value], |r| {
                    r.get::<_, String>(0)
                })
                .optional()?
        {
            let resolved = resolve_merged_project(conn, &pid)?;
            // Do not borrow a path from another repository that already owns a different remote.
            if borrow_blocked_by_git_remote(conn, identity_git_remote.as_deref(), &resolved)? {
                AliasMatch::None
            } else {
                // Keep own-kind matches strictly ahead of borrowed cross-kind path matches.
                if chosen_borrowed.is_none() {
                    chosen_borrowed = Some(resolved.clone());
                }
                matched_egress_ids.insert(pid);
                matched_egress_ids.insert(resolved.clone());
                AliasMatch::Borrowed(resolved)
            }
        } else {
            AliasMatch::None
        };
        alias_matches.push((kind, value, alias_match));
    }

    let matched_by_borrow = chosen_exact.is_none() && chosen_borrowed.is_some();
    let chosen_project_id = chosen_exact.or(chosen_borrowed);
    if has_git_info {
        return Ok(ProjectLookup {
            chosen_project_id,
            matched_by_prefix: false,
            matched_by_borrow,
            alias_matches,
            matched_egress_ids,
        });
    }

    // Without Git info, check ancestor `repo` prefix matches for any unmatched path alias in
    // priority order (`t3_workspace` before `cwd`, §3.13, §4.7).
    let mut prefix_chosen: Option<String> = None;
    for (kind, value, alias_match) in &alias_matches {
        if is_path_alias(*kind)
            && matches!(alias_match, AliasMatch::None)
            && let Some(matches) = resolve_project_matches_by_normalized_path(conn, value)?
        {
            if prefix_chosen.is_none() {
                prefix_chosen = Some(matches.chosen);
            }
            for (raw, canonical) in matches.hits {
                matched_egress_ids.insert(raw);
                matched_egress_ids.insert(canonical);
            }
        }
    }

    if chosen_project_id.is_some() {
        return Ok(ProjectLookup {
            chosen_project_id,
            matched_by_prefix: false,
            matched_by_borrow,
            alias_matches,
            matched_egress_ids,
        });
    }

    if let Some(pid) = prefix_chosen {
        return Ok(ProjectLookup {
            chosen_project_id: Some(pid),
            matched_by_prefix: true,
            matched_by_borrow: false,
            alias_matches,
            matched_egress_ids,
        });
    }

    Ok(ProjectLookup {
        chosen_project_id: None,
        matched_by_prefix: false,
        matched_by_borrow: false,
        alias_matches,
        matched_egress_ids,
    })
}

fn collect_project_group_path_aliases(
    conn: &Connection,
    canonical_project_id: &str,
) -> Result<Vec<String>, StoreError> {
    let group = collect_project_merge_group(conn, canonical_project_id)?;
    let mut aliases: BTreeSet<String> = BTreeSet::new();
    let mut stmt = conn.prepare_cached(
        "SELECT value FROM project_aliases
         WHERE project_id = ?1 AND kind IN ('cwd', 't3_workspace')",
    )?;
    for pid in group {
        let rows = stmt.query_map(params![pid], |r| r.get::<_, String>(0))?;
        for row in rows {
            aliases.insert(row?);
        }
    }
    Ok(aliases.into_iter().collect())
}

fn load_project_kind(conn: &Connection, project_id: &str) -> Result<ProjectKind, StoreError> {
    let kind_s: String = conn.query_row(
        "SELECT kind FROM projects WHERE id = ?1",
        params![project_id],
        |r| r.get(0),
    )?;
    parse_stored::<ProjectKind>(&kind_s, "projects.kind")
}

/// Find unassigned sessions whose `cwd` matches any path alias using `ix_sessions_unassigned_cwd`,
/// assign each to its resolved project (`repo`: prefix; `dir`: exact), and append
/// `change_log('event', eid, 'upsert')` for all events linked to those sessions (§3.8, §3.13).
fn backfill_unassigned_sessions(
    tx: &Transaction<'_>,
    path_aliases: &[String],
    include_subdirectories: bool,
) -> Result<(usize, Vec<EventId>, Option<i64>), StoreError> {
    let mut candidate_sessions: BTreeSet<(String, String)> = BTreeSet::new();

    for alias in path_aliases {
        collect_unassigned_sessions_for_alias(
            tx,
            alias,
            include_subdirectories,
            &mut candidate_sessions,
        )?;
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

fn collect_unassigned_sessions_for_alias(
    tx: &Transaction<'_>,
    alias_path: &str,
    include_subdirectories: bool,
    out: &mut BTreeSet<(String, String)>,
) -> Result<(), StoreError> {
    // Exact path always; subdirectories only for `repo` projects ('0' is the character after '/').
    let exact_range = (alias_path.to_string(), format!("{alias_path}\0"));
    let mut ranges = vec![exact_range];
    if include_subdirectories {
        let base = alias_path.trim_end_matches('/');
        ranges.push((format!("{base}/"), format!("{base}0")));
    }
    let mut stmt = tx.prepare_cached(UNASSIGNED_SESSIONS_BY_CWD_SQL)?;
    for (from, to) in ranges {
        let rows = stmt.query_map(params![from, to], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (sid, cwd) = row?;
            let matched = if include_subdirectories {
                path_matches_prefix(&cwd, alias_path)
            } else {
                normalize_alias_path(&cwd).as_deref() == Some(alias_path)
            };
            if matched {
                out.insert((sid, cwd));
            }
        }
    }
    Ok(())
}
