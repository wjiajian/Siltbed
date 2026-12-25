//! Single-transaction external memory file import (`TruthStore::import_memory`, §2.3).
//!
//! Tracks each external file by keyed HMAC of `(source, locator)` and `(category, title, body)`
//! in `memory_imports` so filenames and deleted content never persist in `store.db`.

use rusqlite::{OptionalExtension, Transaction, params};
use siltbed_core::hash::{import_content_hmac, import_locator_hmac};
use siltbed_core::ids::{MemoryId, ProjectId, VersionId};
use siltbed_core::model::{Category, DomainError, Lifecycle, Scope, Stance};
use siltbed_core::trust::WriteActor;

use crate::memory::{remember_in_tx, validate_and_redact_remember};
use crate::projects::build_encoded_project_index_in_conn;
use crate::truth::{TruthStore, load_tombstone_hmac_key};
use crate::types::{RememberOutcome, RememberRequest, ValidationFailure};
use crate::{StoreError, parse_stored};

/// Input to [`TruthStore::import_memory`] describing one external memory file (§2.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportRequest {
    /// Source identifier matching `[a-z0-9_]{1,32}` (e.g. `"claude_memory"`).
    pub source: String,
    /// Relative path under the vendor home, used solely to derive `locator_hmac`.
    pub locator: String,
    /// Provider recorded on the memory version (e.g. `"claude_code"`).
    pub provider: String,
    /// Encoded project directory name under the vendor home, re-checked in the write transaction
    /// on first import so purged or merged projects cannot be written back into (§2.3).
    pub project_dir: String,
    pub project_id: ProjectId,
    pub category: Category,
    pub title: String,
    pub body: String,
    pub reason: String,
    pub native_session_id: Option<String>,
}

/// Business outcome of [`TruthStore::import_memory`] (§2.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportOutcome {
    /// New memory proposal created.
    Imported {
        memory_id: MemoryId,
        version_id: VersionId,
        commit_seq: i64,
    },
    /// Existing imported memory updated with a new proposed version.
    Updated {
        memory_id: MemoryId,
        version_id: VersionId,
        commit_seq: i64,
    },
    /// Content matched an existing active memory; import row now points to it.
    Deduplicated {
        memory_id: MemoryId,
        version_id: VersionId,
    },
    /// Stored `content_hmac` matches; zero writes.
    Unchanged { memory_id: MemoryId },
    /// Content changed, but the target memory is pinned, archived, or superseded;
    /// only `content_hmac` was updated, no new version written.
    SkippedFrozen { memory_id: MemoryId },
    /// Previously hard-deleted or matched a tombstone (`memory_id IS NULL`); never imported again.
    Blocked,
    /// Encoded project directory no longer maps uniquely to `project_id` at write time; zero writes.
    ProjectUnknown,
    /// Failed memory validation (e.g. body > 16 KiB or invalid title); zero writes.
    Rejected(ValidationFailure),
}

impl TruthStore {
    /// Import or update one external memory file in a single `IMMEDIATE` transaction (§2.3).
    ///
    /// Reuses [`RememberRequest`] validation, redaction, deduplication, and tombstone checks
    /// verbatim so imported memories follow the exact L2 state-machine invariants.
    pub fn import_memory(
        &mut self,
        req: &ImportRequest,
        now_ms: i64,
    ) -> Result<ImportOutcome, StoreError> {
        if !is_valid_import_source(&req.source) {
            return Ok(ImportOutcome::Rejected(ValidationFailure::Domain(
                DomainError::InvalidIdentifier { field: "source" },
            )));
        }
        if req.locator.is_empty() || req.locator.contains('\0') {
            return Ok(ImportOutcome::Rejected(ValidationFailure::Domain(
                DomainError::InvalidIdentifier { field: "locator" },
            )));
        }

        let redactor_override = self.redactor_override();
        let tx = self.write_tx()?;
        let hmac_key = load_tombstone_hmac_key(&tx)?;
        let loc_hmac = import_locator_hmac(&hmac_key, &req.source, &req.locator);
        let cont_hmac = import_content_hmac(&hmac_key, req.category, &req.title, &req.body);

        let existing: Option<(Vec<u8>, Option<String>)> = tx
            .query_row(
                "SELECT content_hmac, memory_id
                 FROM memory_imports
                 WHERE source = ?1 AND locator_hmac = ?2",
                params![req.source, loc_hmac.as_slice()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;

        if let Some((stored_content_hmac, stored_memory_id)) = existing {
            import_existing_in_tx(
                tx,
                redactor_override,
                req,
                &loc_hmac,
                &cont_hmac,
                &stored_content_hmac,
                stored_memory_id,
                now_ms,
            )
        } else {
            import_new_in_tx(tx, redactor_override, req, &loc_hmac, &cont_hmac, now_ms)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn import_existing_in_tx(
    tx: Transaction<'_>,
    redactor_override: Option<siltbed_core::redact::RedactorConfig>,
    req: &ImportRequest,
    loc_hmac: &[u8; 32],
    cont_hmac: &[u8; 32],
    stored_content_hmac: &[u8],
    stored_memory_id: Option<String>,
    now_ms: i64,
) -> Result<ImportOutcome, StoreError> {
    let Some(memory_id) = stored_memory_id else {
        return Ok(ImportOutcome::Blocked);
    };
    if stored_content_hmac == cont_hmac.as_slice() {
        return Ok(ImportOutcome::Unchanged {
            memory_id: MemoryId::from_raw(memory_id),
        });
    }

    let Some((mem_scope, mem_project_id, head_version_id)) =
        load_imported_memory_target(&tx, &memory_id)?
    else {
        return Err(StoreError::CorruptData {
            context: "memory_imports.memory_id",
        });
    };
    if mem_scope != Scope::Project {
        return Err(StoreError::CorruptData {
            context: "memory_imports.scope",
        });
    }
    let target_project = mem_project_id.map_or_else(|| req.project_id.clone(), ProjectId::from_raw);

    let rem_req = build_remember_request(
        req,
        target_project,
        Some(MemoryId::from_raw(memory_id.clone())),
        Some(VersionId::from_raw(head_version_id)),
    );
    let redacted = match validate_and_redact_remember(redactor_override, &rem_req, now_ms)? {
        Ok(r) => r,
        Err(failure) => return Ok(ImportOutcome::Rejected(failure)),
    };

    match remember_in_tx(&tx, &rem_req, &redacted, now_ms)? {
        RememberOutcome::Written {
            state, commit_seq, ..
        } => {
            update_import_row(&tx, &req.source, loc_hmac, cont_hmac, now_ms)?;
            tx.commit()?;
            Ok(ImportOutcome::Updated {
                memory_id: state.memory_id,
                version_id: state.version_id,
                commit_seq,
            })
        }
        RememberOutcome::Duplicate(state) => {
            update_import_row(&tx, &req.source, loc_hmac, cont_hmac, now_ms)?;
            tx.commit()?;
            Ok(ImportOutcome::Deduplicated {
                memory_id: state.memory_id,
                version_id: state.version_id,
            })
        }
        RememberOutcome::RejectedPinned
        | RememberOutcome::RejectedArchived
        | RememberOutcome::RejectedSuperseded => {
            update_import_row(&tx, &req.source, loc_hmac, cont_hmac, now_ms)?;
            tx.commit()?;
            Ok(ImportOutcome::SkippedFrozen {
                memory_id: MemoryId::from_raw(memory_id),
            })
        }
        RememberOutcome::RejectedPurged => {
            upsert_blocked_import(&tx, &req.source, loc_hmac, cont_hmac, now_ms)?;
            tx.commit()?;
            Ok(ImportOutcome::Blocked)
        }
        RememberOutcome::ValidationFailed(failure) => Ok(ImportOutcome::Rejected(failure)),
        _ => Err(StoreError::CorruptData {
            context: "import_memory.update_outcome",
        }),
    }
}

fn import_new_in_tx(
    tx: Transaction<'_>,
    redactor_override: Option<siltbed_core::redact::RedactorConfig>,
    req: &ImportRequest,
    loc_hmac: &[u8; 32],
    cont_hmac: &[u8; 32],
    now_ms: i64,
) -> Result<ImportOutcome, StoreError> {
    // Re-verify project attribution inside the write transaction: between collection and write,
    // the project may have been hard-deleted (aliases cleared) or merged into another project (§2.3).
    let project_index = build_encoded_project_index_in_conn(&tx)?;
    let Some(matched_project) = project_index.get_unique(&req.project_dir) else {
        return Ok(ImportOutcome::ProjectUnknown);
    };
    if matched_project != &req.project_id {
        return Ok(ImportOutcome::ProjectUnknown);
    }

    let rem_req = build_remember_request(req, matched_project.clone(), None, None);
    let redacted = match validate_and_redact_remember(redactor_override, &rem_req, now_ms)? {
        Ok(r) => r,
        Err(failure) => return Ok(ImportOutcome::Rejected(failure)),
    };

    match remember_in_tx(&tx, &rem_req, &redacted, now_ms)? {
        RememberOutcome::Written {
            state, commit_seq, ..
        } => {
            insert_import_row(
                &tx,
                &req.source,
                loc_hmac,
                cont_hmac,
                Some(state.memory_id.as_str()),
                now_ms,
            )?;
            tx.commit()?;
            Ok(ImportOutcome::Imported {
                memory_id: state.memory_id,
                version_id: state.version_id,
                commit_seq,
            })
        }
        RememberOutcome::Duplicate(state) => {
            insert_import_row(
                &tx,
                &req.source,
                loc_hmac,
                cont_hmac,
                Some(state.memory_id.as_str()),
                now_ms,
            )?;
            tx.commit()?;
            Ok(ImportOutcome::Deduplicated {
                memory_id: state.memory_id,
                version_id: state.version_id,
            })
        }
        RememberOutcome::RejectedPurged => {
            insert_import_row(&tx, &req.source, loc_hmac, cont_hmac, None, now_ms)?;
            tx.commit()?;
            Ok(ImportOutcome::Blocked)
        }
        RememberOutcome::ValidationFailed(failure) => Ok(ImportOutcome::Rejected(failure)),
        _ => Err(StoreError::CorruptData {
            context: "import_memory.create_outcome",
        }),
    }
}

fn is_valid_import_source(source: &str) -> bool {
    (1..=32).contains(&source.len())
        && source
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

fn load_imported_memory_target(
    tx: &Transaction<'_>,
    memory_id: &str,
) -> Result<Option<(Scope, Option<String>, String)>, StoreError> {
    let raw: Option<(String, Option<String>, String)> = tx
        .query_row(
            "SELECT scope, project_id, head_version_id FROM memories WHERE id = ?1",
            params![memory_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((scope_s, project_id, head_version_id)) = raw else {
        return Ok(None);
    };
    let scope = parse_stored::<Scope>(&scope_s, "memories.scope")?;
    Ok(Some((scope, project_id, head_version_id)))
}

fn build_remember_request(
    req: &ImportRequest,
    project_id: ProjectId,
    memory_id: Option<MemoryId>,
    expected_version: Option<VersionId>,
) -> RememberRequest {
    RememberRequest {
        actor: WriteActor::Agent,
        scope: Scope::Project,
        project_id: Some(project_id),
        origin_project_id: None,
        lifecycle: Lifecycle::Durable,
        topic_key: None,
        memory_id,
        expected_version,
        supersedes_memory_id: None,
        supersede_decision: None,
        category: req.category,
        stance: Stance::Affirmed,
        title: req.title.clone(),
        body: req.body.clone(),
        reason: req.reason.clone(),
        quote: None,
        unverified_quote: None,
        refs: Vec::new(),
        provider: Some(req.provider.clone()),
        native_session_id: req.native_session_id.clone(),
        git_branch: None,
        confidence: 1.0,
        valid_from: None,
        valid_to: None,
        expires_at: None,
        allow_global_policy_override: false,
        idempotency_key: None,
    }
}

fn insert_import_row(
    tx: &Transaction<'_>,
    source: &str,
    locator_hmac: &[u8; 32],
    content_hmac: &[u8; 32],
    memory_id: Option<&str>,
    now_ms: i64,
) -> Result<(), StoreError> {
    tx.execute(
        "INSERT INTO memory_imports(source, locator_hmac, content_hmac, memory_id, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            source,
            locator_hmac.as_slice(),
            content_hmac.as_slice(),
            memory_id,
            now_ms,
        ],
    )?;
    Ok(())
}

fn update_import_row(
    tx: &Transaction<'_>,
    source: &str,
    locator_hmac: &[u8; 32],
    content_hmac: &[u8; 32],
    now_ms: i64,
) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE memory_imports
         SET content_hmac = ?1, updated_at = ?2
         WHERE source = ?3 AND locator_hmac = ?4",
        params![
            content_hmac.as_slice(),
            now_ms,
            source,
            locator_hmac.as_slice()
        ],
    )?;
    Ok(())
}

fn upsert_blocked_import(
    tx: &Transaction<'_>,
    source: &str,
    locator_hmac: &[u8; 32],
    content_hmac: &[u8; 32],
    now_ms: i64,
) -> Result<(), StoreError> {
    tx.execute(
        "INSERT INTO memory_imports(source, locator_hmac, content_hmac, memory_id, updated_at)
         VALUES (?1, ?2, ?3, NULL, ?4)
         ON CONFLICT(source, locator_hmac) DO UPDATE SET
            content_hmac = excluded.content_hmac,
            memory_id = NULL,
            updated_at = excluded.updated_at",
        params![
            source,
            locator_hmac.as_slice(),
            content_hmac.as_slice(),
            now_ms
        ],
    )?;
    Ok(())
}
