//! Collection-round step for importing Claude Code memory files (§2.3).
//!
//! Runs after T3 author attribution and before `verify_changed_events`. Files are never modified,
//! renamed, or deleted; unchanged `(len, mtime_ns)` files are skipped without re-reading.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use siltbed_adapters::claude_memory::{
    CLAUDE_MEMORY_IMPORT_REASON, CLAUDE_MEMORY_PROVIDER, CLAUDE_MEMORY_SOURCE, ReadMemoryError,
    discover, read_memory_file,
};
use siltbed_core::api::human::MemoryImportSummary;
use siltbed_core::ids::ProjectId;
use siltbed_store::{EncodedProjectIndex, ImportOutcome, ImportRequest, StoreError, TruthStore};
use tracing::warn;

use crate::clock::Clock;
use crate::collect::CollectError;
use crate::collect::round::contain;
use crate::writer::{Priority, WriterError, WriterHandle};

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
    cache: HashMap<String, CachedFile>,
}

impl ClaudeMemoryImporter {
    pub(crate) fn run(
        &mut self,
        claude_home: Option<&Path>,
        ro_truth: &TruthStore,
        writer: &WriterHandle,
        clock: &Clock,
        check_can_run: &impl Fn() -> Result<(), CollectError>,
    ) -> Result<MemoryImportSummary, CollectError> {
        let Some(claude_home) = claude_home else {
            self.cache.clear();
            return Ok(MemoryImportSummary::default());
        };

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
            self.process_file(&file, &project_index, writer, clock, &mut summary)?;
        }

        self.cache.retain(|loc, _| seen_locators.contains(loc));
        Ok(summary)
    }

    fn process_file(
        &mut self,
        file: &siltbed_adapters::claude_memory::MemoryFile,
        project_index: &EncodedProjectIndex,
        writer: &WriterHandle,
        clock: &Clock,
        summary: &mut MemoryImportSummary,
    ) -> Result<(), CollectError> {
        let Some(project_id) = project_index.get_unique(&file.project_dir).cloned() else {
            summary.project_unknown += 1;
            self.cache.remove(&file.locator);
            return Ok(());
        };

        let now_ms = clock();
        let mtime_ms = file.mtime_ns.div_euclid(1_000_000);
        if now_ms.saturating_sub(mtime_ms) < MEMORY_IMPORT_SETTLE_MS {
            self.cache.remove(&file.locator);
            return Ok(());
        }

        if let Some(cached) = self.cache.get(&file.locator)
            && cached.len == file.len
            && cached.mtime_ns == file.mtime_ns
            && cached.project_id == project_id
        {
            record_cached_skip(cached.status, summary);
            return Ok(());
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
                return Ok(());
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
                return Ok(());
            }
            Err(ReadMemoryError::Unreadable) => {
                summary.unreadable += 1;
                self.cache.remove(&file.locator);
                return Ok(());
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

        let step = contain(|| run_import_job(writer, req, now_ms))?;
        let status = match step {
            Ok(ImportOutcome::Imported { .. }) => {
                summary.imported += 1;
                Some(CachedStatus::Accepted)
            }
            Ok(ImportOutcome::Updated { .. }) => {
                summary.updated += 1;
                Some(CachedStatus::Accepted)
            }
            Ok(
                ImportOutcome::Deduplicated { .. }
                | ImportOutcome::Unchanged { .. }
                | ImportOutcome::SkippedFrozen { .. },
            ) => Some(CachedStatus::Accepted),
            Ok(ImportOutcome::Blocked) => {
                summary.blocked += 1;
                Some(CachedStatus::Blocked)
            }
            Ok(ImportOutcome::ProjectUnknown) => {
                summary.project_unknown += 1;
                None
            }
            Ok(ImportOutcome::Rejected(_)) => {
                summary.rejected += 1;
                Some(CachedStatus::Rejected)
            }
            Err(code) => {
                warn!(code, "claude memory import failed for one file");
                summary.unreadable += 1;
                None
            }
        };
        if let Some(status) = status {
            self.cache_file(&file.locator, file.len, file.mtime_ns, project_id, status);
        } else {
            self.cache.remove(&file.locator);
        }
        Ok(())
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
    req: ImportRequest,
    now_ms: i64,
) -> Result<ImportOutcome, CollectError> {
    match writer.run_blocking(Priority::Low, move |truth| {
        truth.import_memory(&req, now_ms)
    }) {
        Ok(outcome) => Ok(outcome),
        Err(WriterError::ShuttingDown | WriterError::Halted) => Err(CollectError::Stopped),
        Err(WriterError::Store(err)) => {
            if err.corruption().is_some() {
                Err(CollectError::Stopped)
            } else {
                Err(CollectError::Store(err))
            }
        }
        Err(WriterError::JobPanicked) => Err(CollectError::Store(StoreError::CorruptData {
            context: "writer_job_panicked",
        })),
    }
}
