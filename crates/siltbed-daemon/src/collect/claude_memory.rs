//! Collection-round step for importing Claude Code memory files (§2.3).
//!
//! Runs after T3 author attribution and before `verify_changed_events`. Files are never modified,
//! renamed, or deleted; unchanged `(len, mtime_ns)` files are skipped without re-reading.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use siltbed_adapters::claude_memory::{
    CLAUDE_MEMORY_IMPORT_REASON, CLAUDE_MEMORY_PROVIDER, CLAUDE_MEMORY_SOURCE, ReadMemoryError,
    discover, read_memory_file,
};
use siltbed_core::api::human::MemoryImportSummary;
use siltbed_core::ids::ProjectId;
use siltbed_store::{EncodedProjectIndex, ImportOutcome, ImportRequest, TruthStore};
use tracing::warn;

use crate::clock::Clock;
use crate::collect::CollectError;
use crate::collect::round::{ProviderJobOutcome, contain, run_provider_writer_job};
use crate::writer::WriterHandle;

/// Minimum quiet window after a memory file's last modification before importing (5 minutes, §2.3).
pub(crate) const MEMORY_IMPORT_SETTLE_MS: i64 = 5 * 60 * 1_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CachedStatus {
    Accepted,
    TooLarge,
    InvalidFormat,
    Blocked,
    Rejected,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CachedFile {
    len: u64,
    mtime_ns: i64,
    project_id: ProjectId,
    status: CachedStatus,
}

/// Stateful per-collector importer caching `(len, mtime_ns)` so unchanged memory files are not
/// re-read on every round (§2.3).
#[derive(Default)]
pub(crate) struct ClaudeMemoryImporter {
    last_claude_home: Option<PathBuf>,
    cache: HashMap<String, CachedFile>,
}

impl ClaudeMemoryImporter {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn run(
        &mut self,
        claude_home: Option<&Path>,
        expected_root_dir: Option<&str>,
        ro_truth: &TruthStore,
        writer: &WriterHandle,
        clock: &Clock,
        check_can_run: &impl Fn() -> Result<(), CollectError>,
    ) -> Result<MemoryImportSummary, CollectError> {
        let Some(claude_home) = claude_home else {
            self.last_claude_home = None;
            self.cache.clear();
            return Ok(MemoryImportSummary::default());
        };

        if self.last_claude_home.as_deref() != Some(claude_home) {
            self.cache.clear();
            self.last_claude_home = Some(claude_home.to_path_buf());
        }

        // `claude_home` was resolved at round start; the source may have been disabled or
        // redirected since (§8.3, §8.4).
        if !ro_truth.is_source_active_with_root(CLAUDE_MEMORY_PROVIDER, expected_root_dir)? {
            self.cache.clear();
            return Ok(MemoryImportSummary::default());
        }

        let discovery = discover(claude_home);
        let mut summary = MemoryImportSummary {
            files: discovery.files.len(),
            unreadable: discovery.unreadable,
            ..MemoryImportSummary::default()
        };

        if discovery.files.is_empty() {
            self.cache.clear();
            return Ok(summary);
        }

        let project_index = ro_truth.encoded_project_index()?;
        let mut seen_locators = HashSet::with_capacity(discovery.files.len());

        for file in discovery.files {
            check_can_run()?;
            seen_locators.insert(file.locator.clone());
            if !ro_truth.is_source_active_with_root(CLAUDE_MEMORY_PROVIDER, expected_root_dir)?
                || !self.process_file(
                    &file,
                    expected_root_dir,
                    &project_index,
                    writer,
                    clock,
                    &mut summary,
                )?
            {
                // Claude Code was disabled or redirected mid-round; stop without caching or
                // flagging errors.
                self.cache.clear();
                return Ok(MemoryImportSummary::default());
            }
        }

        self.cache.retain(|loc, _| seen_locators.contains(loc));
        Ok(summary)
    }

    fn process_file(
        &mut self,
        file: &siltbed_adapters::claude_memory::MemoryFile,
        expected_root_dir: Option<&str>,
        project_index: &EncodedProjectIndex,
        writer: &WriterHandle,
        clock: &Clock,
        summary: &mut MemoryImportSummary,
    ) -> Result<bool, CollectError> {
        let Some(project_id) = project_index.get_unique(&file.project_dir).cloned() else {
            summary.project_unknown += 1;
            self.cache.remove(&file.locator);
            return Ok(true);
        };

        let now_ms = clock();
        let mtime_ms = file.mtime_ns.div_euclid(1_000_000);
        if now_ms.saturating_sub(mtime_ms) < MEMORY_IMPORT_SETTLE_MS {
            self.cache.remove(&file.locator);
            return Ok(true);
        }

        if let Some(cached) = self.cache.get(&file.locator)
            && cached.len == file.len
            && cached.mtime_ns == file.mtime_ns
            && cached.project_id == project_id
        {
            record_cached_skip(cached.status, summary);
            return Ok(true);
        }

        let parsed = match read_memory_file(file) {
            Ok(parsed) => parsed,
            Err(ReadMemoryError::TooLarge) => {
                summary.too_large += 1;
                self.cache_file(
                    &file.locator,
                    file.len,
                    file.mtime_ns,
                    project_id,
                    CachedStatus::TooLarge,
                );
                return Ok(true);
            }
            Err(ReadMemoryError::InvalidFormat) => {
                summary.invalid_format += 1;
                self.cache_file(
                    &file.locator,
                    file.len,
                    file.mtime_ns,
                    project_id,
                    CachedStatus::InvalidFormat,
                );
                return Ok(true);
            }
            Err(ReadMemoryError::Unreadable) => {
                summary.unreadable += 1;
                self.cache.remove(&file.locator);
                return Ok(true);
            }
        };

        let req = ImportRequest {
            source: CLAUDE_MEMORY_SOURCE.to_owned(),
            locator: file.locator.clone(),
            provider: CLAUDE_MEMORY_PROVIDER.to_owned(),
            project_dir: file.project_dir.clone(),
            project_id: project_id.clone(),
            category: parsed.category,
            title: parsed.title,
            body: parsed.body,
            reason: CLAUDE_MEMORY_IMPORT_REASON.to_owned(),
            native_session_id: parsed.native_session_id,
        };

        let step = contain(|| run_import_job(writer, expected_root_dir, req, now_ms))?;
        match record_import_step(&step, summary) {
            ImportStepAction::StopDisabled => {
                self.cache.remove(&file.locator);
                return Ok(false);
            }
            ImportStepAction::Cache(cached_status) => {
                self.cache_file(
                    &file.locator,
                    file.len,
                    file.mtime_ns,
                    project_id,
                    cached_status,
                );
            }
            ImportStepAction::Uncache => {
                self.cache.remove(&file.locator);
            }
        }
        Ok(true)
    }

    fn cache_file(
        &mut self,
        locator: &str,
        len: u64,
        mtime_ns: i64,
        project_id: ProjectId,
        status: CachedStatus,
    ) {
        self.cache.insert(
            locator.to_owned(),
            CachedFile {
                len,
                mtime_ns,
                project_id,
                status,
            },
        );
    }
}

enum ImportStepAction {
    StopDisabled,
    Cache(CachedStatus),
    Uncache,
}

fn record_import_step(
    step: &Result<ProviderJobOutcome<ImportOutcome>, &'static str>,
    summary: &mut MemoryImportSummary,
) -> ImportStepAction {
    match step {
        Ok(ProviderJobOutcome::SkippedDisabled) => ImportStepAction::StopDisabled,
        Ok(ProviderJobOutcome::Ran(ImportOutcome::Imported { .. })) => {
            summary.imported += 1;
            ImportStepAction::Cache(CachedStatus::Accepted)
        }
        Ok(ProviderJobOutcome::Ran(ImportOutcome::Updated { .. })) => {
            summary.updated += 1;
            ImportStepAction::Cache(CachedStatus::Accepted)
        }
        Ok(ProviderJobOutcome::Ran(
            ImportOutcome::Deduplicated { .. }
            | ImportOutcome::Unchanged { .. }
            | ImportOutcome::SkippedFrozen { .. },
        )) => ImportStepAction::Cache(CachedStatus::Accepted),
        Ok(ProviderJobOutcome::Ran(ImportOutcome::Blocked)) => {
            summary.blocked += 1;
            ImportStepAction::Cache(CachedStatus::Blocked)
        }
        Ok(ProviderJobOutcome::Ran(ImportOutcome::ProjectUnknown)) => {
            summary.project_unknown += 1;
            ImportStepAction::Uncache
        }
        Ok(ProviderJobOutcome::Ran(ImportOutcome::Rejected(_))) => {
            summary.rejected += 1;
            ImportStepAction::Cache(CachedStatus::Rejected)
        }
        Err(code) => {
            warn!(code, "claude memory import failed for one file");
            summary.unreadable += 1;
            ImportStepAction::Uncache
        }
    }
}

fn record_cached_skip(status: CachedStatus, summary: &mut MemoryImportSummary) {
    match status {
        CachedStatus::Accepted => {}
        CachedStatus::TooLarge => summary.too_large += 1,
        CachedStatus::InvalidFormat => summary.invalid_format += 1,
        CachedStatus::Blocked => summary.blocked += 1,
        CachedStatus::Rejected => summary.rejected += 1,
    }
}

fn run_import_job(
    writer: &WriterHandle,
    expected_root_dir: Option<&str>,
    req: ImportRequest,
    now_ms: i64,
) -> Result<ProviderJobOutcome<ImportOutcome>, CollectError> {
    run_provider_writer_job(
        writer,
        CLAUDE_MEMORY_PROVIDER,
        expected_root_dir,
        move |truth| truth.import_memory(&req, now_ms),
    )
}
