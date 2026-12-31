//! Execution of a single collection round: discover -> ingest -> attribute -> verify (§3.13).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::{self, BufRead, BufReader, ErrorKind, Read};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use serde::Deserialize;
use siltbed_adapters::t3::{attribute, enrich};
use siltbed_adapters::{
    AdapterError, AdapterVersions, DiscoveredSource, ParseLimits, SOURCES, SessionMeta,
    SourceState as AdapterSourceState, TranscriptAdapter, VendorHomes, find_source,
};
use siltbed_core::api::human::{MemoryImportSummary, ScanReport, SourceErrorBrief, SourceSetting};
use siltbed_core::ingest::{MAX_INGEST_BATCH_EVENTS, NormalizedEvent, SourceCursor, is_t3_verdict};
use siltbed_core::model::TranscriptRole;
use siltbed_core::paths::SiltbedPaths;
use siltbed_core::reflect::ReflectEngineKind;
use siltbed_core::t3::{T3Session, T3Sessions};
use siltbed_store::{
    AttributionCandidate, EnsureProjectOutcome, IngestBatch, IngestOutcome, ProjectIdentity,
    SessionInput, SourceFile, StoreError, T3Reader, T3Unavailable, TruthStore,
    is_cwd_inside_reflect_run_dir_path,
};
use tracing::warn;

use crate::clock::Clock;
#[cfg(test)]
use crate::collect::CollectorTestHooks;
use crate::collect::claude_memory::ClaudeMemoryImporter;
use crate::collect::logic::{
    AttributionCheckInput, AttributionCheckState, FileSig, ReadPlan, SourceOrderKey, T3FileSig,
    backoff_duration_ms, compute_attribution_stamp, plan_source_read, project_identity_from_meta,
    should_check_attribution, should_submit_batch, sort_sources_by_mtime_desc,
};
use crate::collect::watch::DirWatcher;
use crate::collect::{CollectError, ReflectCollectorHooks};
use crate::writer::{Priority, WriterError, WriterHandle};

/// Outcome of a provider-scoped collector writer job (§8.3).
pub(crate) enum ProviderJobOutcome<T> {
    Ran(T),
    /// The provider was disabled in `store.db` before this job executed; zero writes occurred.
    SkippedDisabled,
}

/// Compute the set of existing directories to watch for the given persisted `source_settings`
/// (§8.1, §8.3, §8.4). Disabled sources are excluded so edits in their directories never wake the
/// collector; T3's `userdata` directory is watched only while at least one source is enabled.
pub(crate) fn watch_dirs_for_settings(
    default_homes: &VendorHomes,
    settings: &[SourceSetting],
) -> HashSet<PathBuf> {
    let resolved_defaults = resolve_vendor_homes(default_homes);
    let mut out = HashSet::new();
    let mut any_enabled = false;

    for desc in SOURCES {
        let setting = settings.iter().find(|s| s.provider == desc.provider_id);
        let enabled = setting.is_none_or(|s| s.enabled);
        if !enabled {
            continue;
        }
        any_enabled = true;
        let dir = match setting.and_then(|s| s.root_dir.as_deref()) {
            Some(custom) => {
                let path = PathBuf::from(custom);
                fs::canonicalize(&path).unwrap_or(path)
            }
            None => match resolved_defaults.root_for(desc.provider_id) {
                Some(default_dir) => default_dir.to_path_buf(),
                None => continue,
            },
        };
        if fs::metadata(&dir).is_ok_and(|meta| meta.is_dir()) {
            out.insert(dir);
        }
    }

    if any_enabled && let Some(t3_root) = resolved_defaults.t3 {
        // T3 also keeps whole worktrees in its home. Builds there would wake the collector all the time.
        let t3_userdata = t3_root.join("userdata");
        if fs::metadata(&t3_userdata).is_ok_and(|meta| meta.is_dir()) {
            out.insert(t3_userdata);
        }
    }

    out
}

/// Maximum memory budget for re-parsing a session's user prompts during T3 attribution (§3.13).
const MAX_ATTRIBUTION_BYTES: usize = 64 << 20;
const PER_USER_EVENT_OVERHEAD_BYTES: usize = 512;

/// Canonicalize existing vendor root directories before discovery and watching (§3.13 step 1).
pub(crate) fn resolve_vendor_homes(homes: &VendorHomes) -> VendorHomes {
    let resolve = |opt: &Option<PathBuf>| -> Option<PathBuf> {
        opt.as_ref()
            .map(|path| fs::canonicalize(path).unwrap_or_else(|_| path.clone()))
    };
    VendorHomes {
        claude: resolve(&homes.claude),
        codex: resolve(&homes.codex),
        gemini: resolve(&homes.gemini),
        t3: resolve(&homes.t3),
    }
}

#[derive(Debug, Clone)]
struct BackoffEntry {
    provider: String,
    error_code: &'static str,
    failures: u32,
    backoff_until_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum T3RoundStatus {
    Unavailable,
    Cached(T3FileSig),
    Live(T3FileSig),
}

struct T3Cache {
    cached_sig: Option<T3FileSig>,
    cached_sessions: Option<T3Sessions>,
    cached_unplaced: Arc<[String]>,
    round_status: T3RoundStatus,
    round_reader: Option<T3Reader>,
}

impl T3Cache {
    fn new() -> Self {
        Self {
            cached_sig: None,
            cached_sessions: None,
            cached_unplaced: Arc::from([]),
            round_status: T3RoundStatus::Unavailable,
            round_reader: None,
        }
    }

    /// Inspect `statev2.sqlite` and its `-wal` sidecar at the start of a round, reusing cached
    /// sessions when both file signatures are unchanged (§3.13).
    fn begin_round(&mut self, db_path: Option<&Path>) {
        self.round_reader = None;
        let Some(db_path) = db_path else {
            self.clear_cache();
            return;
        };
        let sig = stat_t3_db(db_path);
        if sig.main.is_none() {
            self.clear_cache();
            return;
        }
        if self.cached_sig == Some(sig) && self.cached_sessions.is_some() {
            self.round_status = T3RoundStatus::Cached(sig);
            return;
        }
        self.refresh_live(db_path, sig);
    }

    /// Open `T3Reader` and verify it is currently readable (catching `BEGIN EXCLUSIVE` locks even
    /// when file mtime/length did not change).
    fn ensure_live(&mut self, db_path: Option<&Path>) -> bool {
        match self.round_status {
            T3RoundStatus::Live(_) => true,
            T3RoundStatus::Unavailable => false,
            T3RoundStatus::Cached(sig) => {
                let Some(db_path) = db_path else {
                    self.clear_cache();
                    return false;
                };
                self.refresh_live(db_path, sig)
            }
        }
    }

    fn refresh_live(&mut self, db_path: &Path, sig: T3FileSig) -> bool {
        match T3Reader::open(db_path).and_then(|reader| {
            let sessions = reader.sessions()?;
            Ok((reader, sessions))
        }) {
            Ok((reader, sessions)) => {
                self.cached_sig = Some(sig);
                self.cached_unplaced = Arc::from(sessions.unplaced_thread_ids.as_slice());
                self.cached_sessions = Some(sessions);
                self.round_reader = Some(reader);
                self.round_status = T3RoundStatus::Live(sig);
                true
            }
            Err(err) => {
                log_t3_unavailable(err);
                self.clear_cache();
                false
            }
        }
    }

    fn clear_cache(&mut self) {
        self.cached_sig = None;
        self.cached_sessions = None;
        self.cached_unplaced = Arc::from([]);
        self.round_reader = None;
        self.round_status = T3RoundStatus::Unavailable;
    }

    fn end_round(&mut self) {
        // Never hold a SQLite reader open against T3's database while idle between rounds.
        self.round_reader = None;
        if let T3RoundStatus::Live(sig) = self.round_status {
            self.round_status = T3RoundStatus::Cached(sig);
        }
    }

    fn is_available(&self) -> bool {
        !matches!(self.round_status, T3RoundStatus::Unavailable)
    }

    fn current_sig(&self) -> Option<T3FileSig> {
        match self.round_status {
            T3RoundStatus::Unavailable => None,
            T3RoundStatus::Cached(sig) | T3RoundStatus::Live(sig) => Some(sig),
        }
    }

    fn sessions(&self) -> Option<&T3Sessions> {
        self.cached_sessions.as_ref()
    }
}

pub(crate) struct CollectorRunner {
    ro_truth: TruthStore,
    writer: WriterHandle,
    reflect_run_dir: String,
    home: Option<PathBuf>,
    homes: VendorHomes,
    clock: Clock,
    limits: ParseLimits,
    stop_flag: Arc<AtomicBool>,
    shared_errors: Arc<Mutex<Vec<SourceErrorBrief>>>,
    shared_memory_imports: Arc<Mutex<MemoryImportSummary>>,
    watcher: Arc<Mutex<DirWatcher>>,
    reflect_hooks: ReflectCollectorHooks,
    notified_leaked_locators: HashSet<(String, String)>,
    backoff: HashMap<(String, String), BackoffEntry>,
    root_dir_errors: HashMap<String, &'static str>,
    t3_cache: T3Cache,
    last_checks: HashMap<(String, String), AttributionCheckState>,
    claude_memory: ClaudeMemoryImporter,
    #[cfg(test)]
    test_hooks: Arc<CollectorTestHooks>,
}

impl CollectorRunner {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        ro_truth: TruthStore,
        writer: WriterHandle,
        paths: &SiltbedPaths,
        home: Option<PathBuf>,
        homes: VendorHomes,
        clock: Clock,
        limits: ParseLimits,
        stop_flag: Arc<AtomicBool>,
        shared_errors: Arc<Mutex<Vec<SourceErrorBrief>>>,
        shared_memory_imports: Arc<Mutex<MemoryImportSummary>>,
        watcher: Arc<Mutex<DirWatcher>>,
        reflect_hooks: ReflectCollectorHooks,
        #[cfg(test)] test_hooks: Arc<CollectorTestHooks>,
    ) -> Self {
        let reflect_run_dir = paths.reflect_run_dir().to_string_lossy().into_owned();
        Self {
            ro_truth,
            writer,
            reflect_run_dir,
            home,
            homes,
            clock,
            limits,
            stop_flag,
            shared_errors,
            shared_memory_imports,
            watcher,
            reflect_hooks,
            notified_leaked_locators: HashSet::new(),
            backoff: HashMap::new(),
            root_dir_errors: HashMap::new(),
            t3_cache: T3Cache::new(),
            last_checks: HashMap::new(),
            claude_memory: ClaudeMemoryImporter::default(),
            #[cfg(test)]
            test_hooks,
        }
    }

    pub(crate) fn resolved_homes(&self) -> VendorHomes {
        resolve_vendor_homes(&self.homes)
    }

    /// Re-read `source_settings` from `store.db` and rebuild directory watches while holding the
    /// watcher lock continuously so concurrent disable/change notifications always win last.
    /// On read error, clears all watches (fail closed) and returns the error (§8.2, §8.3).
    pub(crate) fn sync_watches_from_truth(&self) -> Result<Vec<SourceSetting>, CollectError> {
        let mut watcher = self.watcher.lock().unwrap_or_else(PoisonError::into_inner);
        match self.ro_truth.source_settings() {
            Ok(settings) => {
                #[cfg(test)]
                self.test_hooks.pause_after_sync_settings_read();
                let targets = watch_dirs_for_settings(&self.homes, &settings);
                watcher.ensure_watches(&targets);
                Ok(settings)
            }
            Err(err) => {
                watcher.ensure_watches(&HashSet::new());
                Err(CollectError::Store(err))
            }
        }
    }

    /// Execute one complete collection round (§3.13, §8):
    /// read settings -> update watches -> discover enabled -> ingest -> attribute -> memory import -> verify.
    pub(crate) fn run_round(&mut self) -> Result<ScanReport, CollectError> {
        self.check_can_run()?;

        // Always re-read `source_settings` from `store.db` at the start of every round. If the
        // table is unreadable/corrupt, collect nothing for any provider and report the error (§8.2).
        let settings = self.sync_watches_from_truth()?;
        let enabled_providers: HashSet<String> = settings
            .iter()
            .filter(|s| s.enabled)
            .map(|s| s.provider.clone())
            .collect();
        let round_root_dirs: HashMap<String, Option<String>> = settings
            .iter()
            .map(|s| (s.provider.clone(), s.root_dir.clone()))
            .collect();

        self.prune_disabled_errors(&enabled_providers);

        let resolved_homes = self.resolved_homes();
        let t3_db_path = resolved_homes
            .t3
            .as_ref()
            .map(|root| root.join("userdata").join("statev2.sqlite"));

        let (discovered, claude_effective_root) =
            discover_enabled_sources(&resolved_homes, &settings, &mut self.root_dir_errors);
        self.prune_vanished_errors(&discovered);

        if enabled_providers.is_empty() {
            self.t3_cache.clear_cache();
        } else {
            self.t3_cache.begin_round(t3_db_path.as_deref());
        }
        let outcome = self.run_round_inner(
            &discovered,
            &enabled_providers,
            &round_root_dirs,
            claude_effective_root.as_deref(),
            t3_db_path.as_deref(),
        );
        self.t3_cache.end_round();
        // If any provider was disabled or redirected mid-round, drop stale errors before
        // publishing (§8.3, §8.4, §8.6).
        if let Ok(fresh_settings) = self.ro_truth.source_settings() {
            let fresh_enabled: HashSet<String> = fresh_settings
                .iter()
                .filter(|s| s.enabled)
                .map(|s| s.provider.clone())
                .collect();
            self.prune_disabled_errors(&fresh_enabled);
            for fresh in &fresh_settings {
                if round_root_dirs.get(&fresh.provider) != Some(&fresh.root_dir) {
                    self.backoff
                        .retain(|(provider, _), _| provider != &fresh.provider);
                    self.root_dir_errors.remove(&fresh.provider);
                }
            }
        }
        self.publish_errors();
        match outcome {
            Ok(mut report) => {
                report.source_errors = self.snapshot_errors();
                if let Some(cb) = &self.reflect_hooks.on_round_end {
                    cb();
                }
                Ok(report)
            }
            Err(err) => Err(err),
        }
    }

    fn run_round_inner(
        &mut self,
        discovered: &[DiscoveredWithMeta],
        enabled_providers: &HashSet<String>,
        round_root_dirs: &HashMap<String, Option<String>>,
        claude_home: Option<&Path>,
        t3_db_path: Option<&Path>,
    ) -> Result<ScanReport, CollectError> {
        let mut report = ScanReport {
            sources_scanned: 0,
            batches_ingested: 0,
            attributions_updated: 0,
            verifications_run: 0,
            source_errors: Vec::new(),
            memory_imports: MemoryImportSummary::default(),
        };

        let mut incomplete_sessions: HashSet<(String, String)> = HashSet::new();

        // Steps 2–3: ingest each discovered source in newest-first order.
        for item in discovered {
            self.check_can_run()?;
            let key = (item.source.provider.to_owned(), item.source.locator.clone());
            let now_ms = (self.clock)();
            if self
                .backoff
                .get(&key)
                .is_some_and(|entry| now_ms < entry.backoff_until_ms)
            {
                incomplete_sessions.insert((
                    item.source.provider.to_owned(),
                    item.source.native_session_id.clone(),
                ));
                continue;
            }

            // Re-check before opening: once a source is disabled or redirected mid-round, none of
            // its remaining files from the old setting may be read, not merely not written
            // (§8.3, §8.4).
            let expected_root_dir = round_root_dirs
                .get(item.source.provider)
                .and_then(Option::as_deref);
            let status = if self
                .ro_truth
                .is_source_active_with_root(item.source.provider, expected_root_dir)?
            {
                report.sources_scanned += 1;
                contain(|| self.ingest_one_source(&item.source, expected_root_dir, t3_db_path))?
                    .unwrap_or_else(|code| SourceIngestStatus::Failed { code })
            } else {
                SourceIngestStatus::Disabled
            };
            match status {
                SourceIngestStatus::Done { batches } => {
                    report.batches_ingested += batches;
                    self.backoff.remove(&key);
                }
                SourceIngestStatus::Disabled => {
                    // Disabled or redirected mid-round: drop backoff, do not count as error, skip
                    // attribution (§8.3, §8.4).
                    self.backoff.remove(&key);
                    incomplete_sessions.insert((
                        item.source.provider.to_owned(),
                        item.source.native_session_id.clone(),
                    ));
                }
                SourceIngestStatus::Deferred | SourceIngestStatus::ConflictAbandoned => {
                    incomplete_sessions.insert((
                        item.source.provider.to_owned(),
                        item.source.native_session_id.clone(),
                    ));
                }
                SourceIngestStatus::Failed { code } => {
                    self.record_source_error(key, item.source.provider, code);
                    incomplete_sessions.insert((
                        item.source.provider.to_owned(),
                        item.source.native_session_id.clone(),
                    ));
                }
            }
        }

        // Step 4: T3 author attribution once all sources of each session reached EOF.
        self.check_can_run()?;
        if self.t3_cache.is_available() {
            let updated = self.run_attribution_phase(
                discovered,
                enabled_providers,
                round_root_dirs,
                &incomplete_sessions,
                t3_db_path,
            )?;
            report.attributions_updated = updated;
        }

        // Step 4.5: Import Claude Code memory files after attribution and before verification (§2.3, §8.3).
        let claude_expected_root_dir = round_root_dirs
            .get(siltbed_adapters::claude_memory::CLAUDE_MEMORY_PROVIDER)
            .and_then(Option::as_deref);
        report.memory_imports =
            self.run_claude_memory_phase(claude_home, claude_expected_root_dir)?;

        // Step 5: drain `verify_changed_events` at the end of every round (even empty ones, §3.13).
        // Intentionally NOT gated by any single provider: verifies already-ingested content (§8.3).
        loop {
            self.check_can_run()?;
            let now_ms = (self.clock)();
            let progress = self.run_writer_job(move |truth| truth.verify_changed_events(now_ms))?;
            report.verifications_run += progress.report.processed;
            if !progress.more {
                break;
            }
        }

        Ok(report)
    }

    fn run_claude_memory_phase(
        &mut self,
        claude_home: Option<&Path>,
        expected_root_dir: Option<&str>,
    ) -> Result<MemoryImportSummary, CollectError> {
        self.check_can_run()?;
        let stop_flag = &self.stop_flag;
        let writer = &self.writer;
        let check_can_run = || {
            if stop_flag.load(Ordering::Relaxed) || writer.halted_reason().is_some() {
                Err(CollectError::Stopped)
            } else {
                Ok(())
            }
        };
        let memory_imports = self.claude_memory.run(
            claude_home,
            expected_root_dir,
            &self.ro_truth,
            &self.writer,
            &self.clock,
            &check_can_run,
        )?;
        self.publish_memory_imports(&memory_imports);
        Ok(memory_imports)
    }

    fn ingest_one_source(
        &mut self,
        source: &DiscoveredSource,
        expected_root_dir: Option<&str>,
        t3_db_path: Option<&Path>,
    ) -> Result<SourceIngestStatus, CollectError> {
        let adapter = adapter_for_provider(source.provider)?;
        let current_versions = adapter.versions(source);

        let mut retried_conflict = false;
        let mut total_batches = 0usize;

        loop {
            match self.ingest_source_attempt(
                source,
                expected_root_dir,
                adapter,
                current_versions,
                t3_db_path,
            )? {
                SourceAttempt::Finished(status) => {
                    return Ok(match status {
                        SourceIngestStatus::Done { batches } => SourceIngestStatus::Done {
                            batches: total_batches + batches,
                        },
                        other => other,
                    });
                }
                SourceAttempt::Conflict { batches } => {
                    total_batches += batches;
                    if retried_conflict {
                        return Ok(SourceIngestStatus::ConflictAbandoned);
                    }
                    retried_conflict = true;
                }
            }
        }
    }

    fn ingest_source_attempt(
        &mut self,
        source: &DiscoveredSource,
        expected_root_dir: Option<&str>,
        adapter: &dyn TranscriptAdapter,
        current_versions: AdapterVersions,
        t3_db_path: Option<&Path>,
    ) -> Result<SourceAttempt, CollectError> {
        self.check_can_run()?;
        if !self
            .ro_truth
            .is_source_active_with_root(source.provider, expected_root_dir)?
        {
            return Ok(SourceAttempt::Finished(SourceIngestStatus::Disabled));
        }

        // Record file length and mtime BEFORE opening the file (§3.13 step 2).
        let file_before = match stat_regular_file(&source.path) {
            Ok(file) => file,
            Err(FileStatError::NotFound) => {
                return Ok(SourceAttempt::Finished(SourceIngestStatus::Done {
                    batches: 0,
                }));
            }
            Err(FileStatError::Other(code)) => {
                return Ok(SourceAttempt::Finished(SourceIngestStatus::Failed { code }));
            }
        };

        let stored = self
            .ro_truth
            .source_state(source.provider, &source.locator)?;
        let is_t3_hosted = self.is_source_t3_hosted(source)?;

        // When `author_rule_version` is behind on a T3-hosted session, confirm T3 is live
        // right now (not merely cached from an earlier round) so a lock defers the reread.
        let author_rule_behind = stored
            .as_ref()
            .is_some_and(|st| st.author_rule_version < current_versions.author_rule);
        let t3_available = if author_rule_behind && is_t3_hosted {
            self.t3_cache.ensure_live(t3_db_path)
        } else {
            self.t3_cache.is_available()
        };

        let plan = plan_source_read(
            stored.as_ref(),
            file_before,
            current_versions,
            is_t3_hosted,
            t3_available,
        );
        if plan == ReadPlan::Skip {
            let status = if author_rule_behind && is_t3_hosted && !t3_available {
                SourceIngestStatus::Deferred
            } else {
                SourceIngestStatus::Done { batches: 0 }
            };
            return Ok(SourceAttempt::Finished(status));
        }

        let reader_state = match plan {
            ReadPlan::Incremental => stored
                .as_ref()
                .map(|st| AdapterSourceState {
                    cursor: st.cursor.clone(),
                    fingerprint: st.fingerprint.clone(),
                })
                .unwrap_or_default(),
            ReadPlan::RereadFromStart => AdapterSourceState::default(),
            ReadPlan::Skip => unreachable!(),
        };

        let mut reader = match adapter.open(source, &reader_state) {
            Ok(reader) => reader,
            Err(err) => {
                return Ok(SourceAttempt::Finished(SourceIngestStatus::Failed {
                    code: error_code_for_adapter(&err),
                }));
            }
        };

        let t3_session = self.find_t3_session(source.provider, &source.native_session_id);
        self.drain_source_batches(
            source,
            expected_root_dir,
            reader.as_mut(),
            stored.as_ref(),
            file_before,
            current_versions,
            plan,
            t3_session.as_ref(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn drain_source_batches(
        &mut self,
        source: &DiscoveredSource,
        expected_root_dir: Option<&str>,
        reader: &mut dyn siltbed_adapters::TranscriptReader,
        stored: Option<&siltbed_store::SourceState>,
        file_before: SourceFile,
        current_versions: AdapterVersions,
        plan: ReadPlan,
        t3_session: Option<&T3Session>,
    ) -> Result<SourceAttempt, CollectError> {
        let mut expected_cursor = stored.map(|st| st.cursor.clone());
        let mut is_first_batch = true;
        let mut batches = 0usize;
        let reflect_kind = reflect_kind_for_provider(source.provider);

        loop {
            self.check_can_run()?;
            let parsed = match reader.next_batch(&self.limits) {
                Ok(batch) => batch,
                Err(err) => {
                    return Ok(SourceAttempt::Finished(SourceIngestStatus::Failed {
                        code: error_code_for_adapter(&err),
                    }));
                }
            };

            // Ignore any Claude Code / Codex transcript whose `cwd` falls under `<root>/run/reflect/`
            // (§10.4): do not ingest any session/events, do not create a project, do not record a
            // source error; advance the source cursor to EOF and notify the reflect worker once.
            if is_first_batch
                && let Some(kind) = reflect_kind
                && self.is_leaked_reflect_transcript(source, &parsed)
            {
                return self.ignore_leaked_reflect_source(
                    source,
                    kind,
                    expected_root_dir,
                    reader,
                    parsed,
                    expected_cursor,
                    file_before,
                    current_versions,
                );
            }

            let batch_reread =
                is_first_batch && (parsed.restarted || plan == ReadPlan::RereadFromStart);

            if should_submit_batch(
                &parsed,
                stored,
                expected_cursor.as_ref(),
                file_before,
                current_versions,
                is_first_batch,
                batch_reread,
            ) {
                #[cfg(test)]
                self.test_hooks.pause_before_ingest_write(source.provider);

                let (mut ingest_batch, project_identity) = self.build_ingest_batch(
                    source,
                    &parsed,
                    expected_cursor.clone(),
                    current_versions,
                    parsed.at_end.then_some(file_before),
                    batch_reread,
                    t3_session,
                );
                let now_ms = (self.clock)();
                let outcome = self.run_provider_ingest_job(
                    source.provider,
                    expected_root_dir,
                    move |truth| {
                        resolve_and_attach_project(
                            truth,
                            &mut ingest_batch,
                            project_identity.as_ref(),
                            now_ms,
                        )?;
                        truth.ingest_batch(&ingest_batch, now_ms)
                    },
                )?;

                match outcome {
                    ProviderJobOutcome::SkippedDisabled => {
                        return Ok(SourceAttempt::Finished(SourceIngestStatus::Disabled));
                    }
                    ProviderJobOutcome::Ran(IngestOutcome::Applied(rep)) => {
                        batches += 1;
                        if rep.cleanup_needed {
                            self.writer.request_cleanup();
                        }
                        expected_cursor = Some(rep.cursor);
                    }
                    ProviderJobOutcome::Ran(IngestOutcome::CursorConflict { .. }) => {
                        return Ok(SourceAttempt::Conflict { batches });
                    }
                    ProviderJobOutcome::Ran(IngestOutcome::InvalidBatch(_)) => {
                        warn!(
                            code = "invalid_ingest_batch",
                            provider = source.provider,
                            "rejected ingest batch"
                        );
                        return Ok(SourceAttempt::Finished(SourceIngestStatus::Failed {
                            code: "invalid_batch",
                        }));
                    }
                }
            }

            is_first_batch = false;
            if parsed.at_end {
                return Ok(SourceAttempt::Finished(SourceIngestStatus::Done {
                    batches,
                }));
            }
        }
    }

    fn is_leaked_reflect_transcript(
        &self,
        source: &DiscoveredSource,
        first_batch: &siltbed_adapters::ParseBatch,
    ) -> bool {
        if let Some(cwd) = first_batch.session.as_ref().and_then(|s| s.cwd.as_deref()) {
            return is_cwd_inside_reflect_run_dir_path(cwd, &self.reflect_run_dir);
        }
        // `cwd` was absent from the head lines parsed by the adapter (e.g. appeared on a later
        // line in Claude Code or after line 0 in Codex): inspect the full transcript before
        // ingesting a single event so a leaked reflect session is never half-ingested (§10.4).
        file_contains_reflect_run_cwd(&source.path, &self.reflect_run_dir)
    }

    #[allow(clippy::too_many_arguments)]
    fn ignore_leaked_reflect_source(
        &mut self,
        source: &DiscoveredSource,
        kind: ReflectEngineKind,
        expected_root_dir: Option<&str>,
        reader: &mut dyn siltbed_adapters::TranscriptReader,
        first_batch: siltbed_adapters::ParseBatch,
        expected_cursor: Option<SourceCursor>,
        file_before: SourceFile,
        current_versions: AdapterVersions,
    ) -> Result<SourceAttempt, CollectError> {
        let mut last = first_batch;
        while !last.at_end {
            self.check_can_run()?;
            match reader.next_batch(&self.limits) {
                Ok(next) => last = next,
                Err(_) => break,
            }
        }

        let cursor_only = IngestBatch {
            provider: source.provider.to_owned(),
            locator: source.locator.clone(),
            expected_cursor,
            next_cursor: last.next.cursor.clone(),
            fingerprint: last.next.fingerprint.clone(),
            parser_version: last.parser_version,
            author_rule_version: current_versions.author_rule,
            file: last.at_end.then_some(file_before),
            reread: false,
            sessions: Vec::new(),
            events: Vec::new(),
            issues: Vec::new(),
        };
        let now_ms = (self.clock)();
        let outcome =
            self.run_provider_ingest_job(source.provider, expected_root_dir, move |truth| {
                truth.ingest_batch(&cursor_only, now_ms)
            })?;

        match outcome {
            ProviderJobOutcome::SkippedDisabled => {
                return Ok(SourceAttempt::Finished(SourceIngestStatus::Disabled));
            }
            ProviderJobOutcome::Ran(IngestOutcome::CursorConflict { .. }) => {
                return Ok(SourceAttempt::Conflict { batches: 0 });
            }
            ProviderJobOutcome::Ran(IngestOutcome::InvalidBatch(_)) => {
                return Ok(SourceAttempt::Finished(SourceIngestStatus::Failed {
                    code: "invalid_batch",
                }));
            }
            ProviderJobOutcome::Ran(IngestOutcome::Applied(_)) => {}
        }

        let leak_key = (source.provider.to_owned(), source.locator.clone());
        if self.notified_leaked_locators.insert(leak_key) {
            warn!(
                code = "session_left_behind",
                provider = source.provider,
                engine_kind = kind.as_str(),
                "ignored transcript under reflect run directory and paused engine"
            );
            if let Some(cb) = &self.reflect_hooks.on_session_left_behind {
                cb(kind);
            }
        }

        Ok(SourceAttempt::Finished(SourceIngestStatus::Done {
            batches: 0,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    fn build_ingest_batch(
        &self,
        source: &DiscoveredSource,
        parsed: &siltbed_adapters::ParseBatch,
        expected_cursor: Option<SourceCursor>,
        current_versions: AdapterVersions,
        file: Option<SourceFile>,
        reread: bool,
        t3_session: Option<&T3Session>,
    ) -> (IngestBatch, Option<ProjectIdentity>) {
        let mut session_meta = parsed.session.clone();
        if session_meta.is_none() && reread {
            // An emptied file has no parsed lines, but must still name its session so
            // `ingest_batch` marks `attribution_due = 1` (§3.13).
            session_meta = Some(SessionMeta {
                native_session_id: source.native_session_id.clone(),
                ..SessionMeta::default()
            });
        }
        if let (Some(meta), Some(t3)) = (session_meta.as_mut(), t3_session) {
            enrich(meta, t3);
        }
        let project_identity =
            project_identity_from_meta(session_meta.as_ref(), t3_session, self.home.as_deref());
        let sessions = session_meta
            .map(|meta| session_input_from_meta(meta, t3_session))
            .into_iter()
            .collect();

        let batch = IngestBatch {
            provider: source.provider.to_owned(),
            locator: source.locator.clone(),
            expected_cursor,
            next_cursor: parsed.next.cursor.clone(),
            fingerprint: parsed.next.fingerprint.clone(),
            parser_version: parsed.parser_version,
            author_rule_version: current_versions.author_rule,
            file,
            reread,
            sessions,
            events: parsed.events.clone(),
            issues: parsed.issues.clone(),
        };
        (batch, project_identity)
    }

    fn run_attribution_phase(
        &mut self,
        discovered: &[DiscoveredWithMeta],
        enabled_providers: &HashSet<String>,
        round_root_dirs: &HashMap<String, Option<String>>,
        incomplete_sessions: &HashSet<(String, String)>,
        t3_db_path: Option<&Path>,
    ) -> Result<usize, CollectError> {
        let Some(t3_sig) = self.t3_cache.current_sig() else {
            return Ok(0);
        };

        // Group discovered sources by `(provider, native_session_id)` in `locator` order (§3.12).
        let mut sources_by_session: BTreeMap<(String, String), Vec<&DiscoveredSource>> =
            BTreeMap::new();
        for item in discovered {
            sources_by_session
                .entry((
                    item.source.provider.to_owned(),
                    item.source.native_session_id.clone(),
                ))
                .or_default()
                .push(&item.source);
        }
        for sources in sources_by_session.values_mut() {
            sources.sort_by(|a, b| a.locator.cmp(&b.locator));
        }

        let candidates: BTreeMap<(String, String), AttributionCandidate> = self
            .ro_truth
            .attribution_candidates()?
            .into_iter()
            .filter(|cand| enabled_providers.contains(cand.provider.as_str()))
            .map(|cand| {
                (
                    (cand.provider.clone(), cand.native_session_id.clone()),
                    cand,
                )
            })
            .collect();

        let mut session_keys: BTreeSet<(String, String)> = candidates.keys().cloned().collect();
        if let Some(t3_sessions) = self.t3_cache.sessions() {
            for s in &t3_sessions.sessions {
                if enabled_providers.contains(s.provider.as_str()) {
                    session_keys.insert((s.provider.clone(), s.native_session_id.clone()));
                }
            }
        }

        let mut updated_sessions = 0usize;

        for key in session_keys {
            self.check_can_run()?;
            let expected_root_dir = round_root_dirs.get(&key.0).and_then(Option::as_deref);
            let step = contain(|| {
                self.maybe_attribute_session(
                    &key,
                    expected_root_dir,
                    candidates.get(&key),
                    &sources_by_session,
                    incomplete_sessions,
                    t3_sig,
                    t3_db_path,
                )
            })?
            .unwrap_or_else(|code| {
                warn!(code, provider = key.0.as_str(), "attribution failed");
                SessionAttributionStep::Skipped
            });
            match step {
                SessionAttributionStep::Updated => updated_sessions += 1,
                SessionAttributionStep::Skipped => {}
                SessionAttributionStep::T3Unavailable => break,
            }
        }

        Ok(updated_sessions)
    }

    #[allow(clippy::too_many_arguments)]
    fn maybe_attribute_session(
        &mut self,
        key: &(String, String),
        expected_root_dir: Option<&str>,
        cand: Option<&AttributionCandidate>,
        sources_by_session: &BTreeMap<(String, String), Vec<&DiscoveredSource>>,
        incomplete_sessions: &HashSet<(String, String)>,
        t3_sig: T3FileSig,
        t3_db_path: Option<&Path>,
    ) -> Result<SessionAttributionStep, CollectError> {
        let (provider, native_session_id) = key;
        if self
            .ro_truth
            .is_session_tombstoned(provider, native_session_id)?
        {
            return Ok(SessionAttributionStep::Skipped);
        }
        if !self.is_session_t3_managed(provider, native_session_id, cand)? {
            if cand.is_some_and(|c| c.due) {
                let p = provider.clone();
                let sid = native_session_id.clone();
                let _ = run_provider_writer_job(
                    &self.writer,
                    provider,
                    expected_root_dir,
                    move |truth| truth.skip_attribution(&p, &sid),
                )?;
            }
            return Ok(SessionAttributionStep::Skipped);
        }

        // Sessions whose sources all vanished keep their existing verdicts (§3.13).
        let Some(session_sources) = sources_by_session.get(key) else {
            return Ok(SessionAttributionStep::Skipped);
        };
        if incomplete_sessions.contains(key) {
            return Ok(SessionAttributionStep::Skipped);
        }

        let readable_locators: Vec<String> = session_sources
            .iter()
            .map(|src| src.locator.clone())
            .collect();
        let ancestor_ids = self.collect_ancestor_native_ids(provider, native_session_id)?;

        let Some((own_thread_ids, unplaced_thread_ids)) =
            self.session_thread_ids(provider, native_session_id, &ancestor_ids)
        else {
            return Ok(SessionAttributionStep::T3Unavailable);
        };

        let now_ms = (self.clock)();
        let check_input = AttributionCheckInput {
            due: cand.is_some_and(|c| c.due),
            has_stored_stamp: cand.is_some_and(|c| c.stamp.is_some()),
            last_check: self.last_checks.get(key),
            current_locators: &readable_locators,
            current_own_thread_ids: &own_thread_ids,
            current_unplaced_thread_ids: &unplaced_thread_ids,
            current_t3_sig: t3_sig,
            last_event_at: cand.and_then(|c| c.last_event_at),
            now_ms,
        };
        if !should_check_attribution(&check_input) {
            return Ok(SessionAttributionStep::Skipped);
        }

        if !self.t3_cache.ensure_live(t3_db_path) {
            return Ok(SessionAttributionStep::T3Unavailable);
        }

        let Some(live) =
            self.load_live_t3_inputs(provider, native_session_id, &ancestor_ids, t3_sig)
        else {
            return Ok(SessionAttributionStep::T3Unavailable);
        };

        // Sync any T3-supplemented parent link to T3's current mapping before attribution (§3.13).
        if !self.sync_t3_parent(
            provider,
            expected_root_dir,
            native_session_id,
            live.t3_session.as_ref(),
        )? {
            return Ok(SessionAttributionStep::Skipped);
        }

        let stamp = compute_attribution_stamp(
            &readable_locators,
            &live.own_thread_ids,
            &live.unplaced_thread_ids,
            &live.messages,
        );
        let check_state = AttributionCheckState {
            locators: readable_locators,
            own_thread_ids: live.own_thread_ids,
            unplaced_thread_ids: live.unplaced_thread_ids,
            t3_sig: live.sig,
            checked_at_ms: now_ms,
        };

        if !cand.is_some_and(|c| c.due) && cand.and_then(|c| c.stamp) == Some(stamp) {
            self.last_checks.insert(key.clone(), check_state);
            return Ok(SessionAttributionStep::Skipped);
        }

        let attributed = self.attribute_one_session(
            provider,
            expected_root_dir,
            native_session_id,
            session_sources,
            live.t3_session.as_ref(),
            &live.messages,
            &stamp,
        )?;
        if attributed {
            self.last_checks.insert(key.clone(), check_state);
            Ok(SessionAttributionStep::Updated)
        } else {
            Ok(SessionAttributionStep::Skipped)
        }
    }

    fn is_session_t3_managed(
        &self,
        provider: &str,
        native_session_id: &str,
        cand: Option<&AttributionCandidate>,
    ) -> Result<bool, StoreError> {
        let has_t3_session = self
            .t3_cache
            .sessions()
            .is_some_and(|s| lookup_t3_session(s, provider, native_session_id).is_some());
        Ok(has_t3_session
            || cand.is_some_and(|c| c.stamp.is_some())
            || self
                .ro_truth
                .session_has_t3_attribution(provider, native_session_id)?)
    }

    fn sync_t3_parent(
        &self,
        provider: &str,
        expected_root_dir: Option<&str>,
        native_session_id: &str,
        t3_session: Option<&T3Session>,
    ) -> Result<bool, CollectError> {
        let p = provider.to_owned();
        let sid = native_session_id.to_owned();
        let t3_parent = t3_session.and_then(|s| s.parent_native_session_id.clone());
        match run_provider_writer_job(&self.writer, provider, expected_root_dir, move |truth| {
            truth.sync_t3_parent_session(&p, &sid, t3_parent.as_deref())
        })? {
            ProviderJobOutcome::Ran(_) => Ok(true),
            ProviderJobOutcome::SkippedDisabled => Ok(false),
        }
    }

    fn session_thread_ids(
        &self,
        provider: &str,
        native_session_id: &str,
        ancestor_ids: &[String],
    ) -> Option<(Vec<String>, Arc<[String]>)> {
        let t3_sessions = self.t3_cache.sessions()?;
        let own = collect_own_t3_sessions(t3_sessions, provider, native_session_id, ancestor_ids);
        let mut own_tids: BTreeSet<String> = BTreeSet::new();
        for s in own {
            for tid in &s.thread_ids {
                own_tids.insert(tid.clone());
            }
        }
        Some((
            own_tids.into_iter().collect(),
            Arc::clone(&self.t3_cache.cached_unplaced),
        ))
    }

    fn load_live_t3_inputs(
        &mut self,
        provider: &str,
        native_session_id: &str,
        ancestor_ids: &[String],
        fallback_sig: T3FileSig,
    ) -> Option<LiveT3Inputs> {
        let t3_sessions = self.t3_cache.sessions()?;
        let reader = self.t3_cache.round_reader.as_ref()?;
        let own = collect_own_t3_sessions(t3_sessions, provider, native_session_id, ancestor_ids);
        let messages = match reader.messages(t3_sessions, &own) {
            Ok(msgs) => msgs,
            Err(err) => {
                log_t3_unavailable(err);
                self.t3_cache.clear_cache();
                return None;
            }
        };
        let mut own_tids: BTreeSet<String> = BTreeSet::new();
        for s in &own {
            for tid in &s.thread_ids {
                own_tids.insert(tid.clone());
            }
        }
        let t3_session = lookup_t3_session(t3_sessions, provider, native_session_id).cloned();
        let unplaced_thread_ids = Arc::clone(&self.t3_cache.cached_unplaced);
        let sig = self.t3_cache.current_sig().unwrap_or(fallback_sig);
        Some(LiveT3Inputs {
            messages,
            t3_session,
            own_thread_ids: own_tids.into_iter().collect(),
            unplaced_thread_ids,
            sig,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn attribute_one_session(
        &mut self,
        provider: &str,
        expected_root_dir: Option<&str>,
        native_session_id: &str,
        session_sources: &[&DiscoveredSource],
        t3_session: Option<&T3Session>,
        messages: &[siltbed_core::t3::T3Message],
        stamp: &[u8; 32],
    ) -> Result<bool, CollectError> {
        let Some(reparsed) =
            self.reparse_session_user_events(session_sources, expected_root_dir)?
        else {
            return Ok(false);
        };
        let mut judged = HashSet::new();

        if !reparsed.over_budget {
            let mut flat_events = reparsed.events;
            attribute(&mut flat_events, messages);

            let mut by_source: Vec<Vec<NormalizedEvent>> = vec![Vec::new(); session_sources.len()];
            for (src_idx, ev) in reparsed.source_indices.into_iter().zip(flat_events) {
                if is_t3_verdict(&ev.author_basis) {
                    by_source[src_idx].push(ev);
                }
            }

            if !self.commit_attributed_events(
                expected_root_dir,
                native_session_id,
                session_sources,
                &reparsed.source_metas,
                t3_session,
                by_source,
                &mut judged,
            )? {
                return Ok(false);
            }
        }

        if !self.finalize_session_attribution(
            provider,
            expected_root_dir,
            native_session_id,
            judged,
            stamp,
        )? {
            return Ok(false);
        }
        Ok(true)
    }

    fn reparse_session_user_events(
        &self,
        session_sources: &[&DiscoveredSource],
        expected_root_dir: Option<&str>,
    ) -> Result<Option<ReparsedSession>, CollectError> {
        let mut events = Vec::new();
        let mut source_indices = Vec::new();
        let mut source_metas: Vec<Option<SessionMeta>> = vec![None; session_sources.len()];
        let mut total_bytes = 0usize;

        for (src_idx, source) in session_sources.iter().enumerate() {
            self.check_can_run()?;
            // Disabled or redirected mid-round: leave the session untouched without re-reading it
            // (§8.3, §8.4).
            if !self
                .ro_truth
                .is_source_active_with_root(source.provider, expected_root_dir)?
            {
                return Ok(None);
            }
            let adapter = adapter_for_provider(source.provider)?;
            let Ok(mut reader) = adapter.open(source, &AdapterSourceState::default()) else {
                return Ok(None);
            };
            loop {
                self.check_can_run()?;
                let Ok(parsed) = reader.next_batch(&self.limits) else {
                    return Ok(None);
                };
                if source_metas[src_idx].is_none()
                    && let Some(meta) = parsed.session
                {
                    source_metas[src_idx] = Some(meta);
                }
                for ev in parsed.events {
                    if ev.role != TranscriptRole::User {
                        continue;
                    }
                    total_bytes = total_bytes
                        .saturating_add(ev.text.len())
                        .saturating_add(PER_USER_EVENT_OVERHEAD_BYTES);
                    if total_bytes > MAX_ATTRIBUTION_BYTES {
                        return Ok(Some(ReparsedSession {
                            events: Vec::new(),
                            source_indices: Vec::new(),
                            source_metas,
                            over_budget: true,
                        }));
                    }
                    source_indices.push(src_idx);
                    events.push(ev);
                }
                if parsed.at_end {
                    break;
                }
            }
        }

        Ok(Some(ReparsedSession {
            events,
            source_indices,
            source_metas,
            over_budget: false,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    fn commit_attributed_events(
        &self,
        expected_root_dir: Option<&str>,
        native_session_id: &str,
        session_sources: &[&DiscoveredSource],
        source_metas: &[Option<SessionMeta>],
        t3_session: Option<&T3Session>,
        by_source: Vec<Vec<NormalizedEvent>>,
        judged: &mut HashSet<String>,
    ) -> Result<bool, CollectError> {
        for (src_idx, events) in by_source.into_iter().enumerate() {
            if events.is_empty() {
                continue;
            }
            let source = session_sources[src_idx];
            let Some(cur_state) = self
                .ro_truth
                .source_state(source.provider, &source.locator)?
            else {
                continue;
            };
            let mut session_meta = source_metas[src_idx]
                .clone()
                .unwrap_or_else(|| SessionMeta {
                    native_session_id: native_session_id.to_owned(),
                    ..SessionMeta::default()
                });
            if let Some(t3) = t3_session {
                enrich(&mut session_meta, t3);
            }
            let project_identity =
                project_identity_from_meta(Some(&session_meta), t3_session, self.home.as_deref());
            let session_input = session_input_from_meta(session_meta, t3_session);

            for chunk in events.chunks(MAX_INGEST_BATCH_EVENTS) {
                self.check_can_run()?;
                let Some(first) = chunk.first() else {
                    continue;
                };
                let mut batch = IngestBatch {
                    provider: source.provider.to_owned(),
                    locator: source.locator.clone(),
                    expected_cursor: Some(cur_state.cursor.clone()),
                    next_cursor: cur_state.cursor.clone(),
                    fingerprint: cur_state.fingerprint.clone(),
                    parser_version: first.parser_version,
                    author_rule_version: first.author_rule_version,
                    file: cur_state.file,
                    reread: false,
                    sessions: vec![session_input.clone()],
                    events: chunk.to_vec(),
                    issues: Vec::new(),
                };
                let identity_for_job = project_identity.clone();
                let now_ms = (self.clock)();
                let outcome = run_provider_writer_job(
                    &self.writer,
                    source.provider,
                    expected_root_dir,
                    move |truth| {
                        resolve_and_attach_project(
                            truth,
                            &mut batch,
                            identity_for_job.as_ref(),
                            now_ms,
                        )?;
                        truth.ingest_batch(&batch, now_ms)
                    },
                )?;
                match outcome {
                    ProviderJobOutcome::Ran(IngestOutcome::Applied(rep)) => {
                        if rep.cleanup_needed {
                            self.writer.request_cleanup();
                        }
                        judged.extend(rep.judged_keys);
                    }
                    ProviderJobOutcome::SkippedDisabled
                    | ProviderJobOutcome::Ran(
                        IngestOutcome::CursorConflict { .. } | IngestOutcome::InvalidBatch(_),
                    ) => {
                        return Ok(false);
                    }
                }
            }
        }
        Ok(true)
    }

    fn finalize_session_attribution(
        &self,
        provider: &str,
        expected_root_dir: Option<&str>,
        native_session_id: &str,
        judged: HashSet<String>,
        stamp: &[u8; 32],
    ) -> Result<bool, CollectError> {
        let judged = Arc::new(judged);
        let mut after: Option<String> = None;
        loop {
            self.check_can_run()?;
            let provider_owned = provider.to_owned();
            let sid = native_session_id.to_owned();
            let judged_ref = Arc::clone(&judged);
            let stamp_copy = *stamp;
            let after_page = after.clone();
            let now_ms = (self.clock)();
            let outcome =
                run_provider_writer_job(&self.writer, provider, expected_root_dir, move |truth| {
                    truth.finish_attribution(
                        &provider_owned,
                        &sid,
                        &judged_ref,
                        &stamp_copy,
                        after_page.as_deref(),
                        now_ms,
                    )
                })?;
            let ProviderJobOutcome::Ran(rep) = outcome else {
                return Ok(false);
            };
            match rep.next {
                Some(next) => after = Some(next),
                None => break,
            }
        }
        Ok(true)
    }

    /// Collect all same-provider ancestor native session IDs from transcript-declared
    /// `sessions.parent_session_id` (`parent_from_t3 = 0`) and T3's current
    /// `parent_native_session_id` mapping, giving transcript-declared parents precedence (§3.13).
    fn collect_ancestor_native_ids(
        &self,
        provider: &str,
        native_session_id: &str,
    ) -> Result<Vec<String>, StoreError> {
        let mut seen: HashSet<String> = HashSet::from([native_session_id.to_owned()]);
        let mut queue: Vec<String> = vec![native_session_id.to_owned()];
        let mut ancestors: Vec<String> = Vec::new();

        while let Some(cur) = queue.pop() {
            let log_ancestors = self.ro_truth.session_ancestor_native_ids(provider, &cur)?;
            let has_log_parent = !log_ancestors.is_empty();
            for parent in log_ancestors {
                if seen.insert(parent.clone()) {
                    ancestors.push(parent.clone());
                    queue.push(parent);
                }
            }
            if !has_log_parent
                && let Some(t3_sessions) = self.t3_cache.sessions()
                && let Some(t3_s) = lookup_t3_session(t3_sessions, provider, &cur)
                && let Some(parent) = t3_s.parent_native_session_id.as_ref()
                && seen.insert(parent.clone())
            {
                ancestors.push(parent.clone());
                queue.push(parent.clone());
            }
        }
        Ok(ancestors)
    }

    fn is_source_t3_hosted(&self, source: &DiscoveredSource) -> Result<bool, StoreError> {
        if source.t3_managed {
            return Ok(true);
        }
        if self
            .find_t3_session(source.provider, &source.native_session_id)
            .is_some()
        {
            return Ok(true);
        }
        self.ro_truth
            .session_has_t3_attribution(source.provider, &source.native_session_id)
    }

    fn find_t3_session(&self, provider: &str, native_session_id: &str) -> Option<T3Session> {
        self.t3_cache
            .sessions()
            .and_then(|s| lookup_t3_session(s, provider, native_session_id))
            .cloned()
    }

    fn record_source_error(
        &mut self,
        key: (String, String),
        provider: &'static str,
        code: &'static str,
    ) {
        let now_ms = (self.clock)();
        let entry = self.backoff.entry(key).or_insert_with(|| BackoffEntry {
            provider: provider.to_owned(),
            error_code: code,
            failures: 0,
            backoff_until_ms: now_ms,
        });
        entry.failures = entry.failures.saturating_add(1);
        entry.error_code = code;
        entry.backoff_until_ms = now_ms.saturating_add(backoff_duration_ms(entry.failures));
        warn!(
            code = entry.error_code,
            provider = entry.provider.as_str(),
            failures = entry.failures,
            backoff_until_ms = entry.backoff_until_ms,
            "collector source failed; backing off"
        );
    }

    fn prune_disabled_errors(&mut self, enabled_providers: &HashSet<String>) {
        self.backoff
            .retain(|(provider, _), _| enabled_providers.contains(provider.as_str()));
        self.root_dir_errors
            .retain(|provider, _| enabled_providers.contains(provider.as_str()));
    }

    fn prune_vanished_errors(&mut self, discovered: &[DiscoveredWithMeta]) {
        let live: HashSet<(&str, &str)> = discovered
            .iter()
            .map(|d| (d.source.provider, d.source.locator.as_str()))
            .collect();
        self.backoff
            .retain(|(provider, locator), _| live.contains(&(provider.as_str(), locator.as_str())));
    }

    fn snapshot_errors(&self) -> Vec<SourceErrorBrief> {
        let mut out: Vec<SourceErrorBrief> = self
            .backoff
            .values()
            .map(|entry| SourceErrorBrief {
                provider: entry.provider.clone(),
                error_code: entry.error_code.to_owned(),
                backoff_until_ms: Some(entry.backoff_until_ms),
            })
            .collect();
        for (provider, error_code) in &self.root_dir_errors {
            out.push(SourceErrorBrief {
                provider: provider.clone(),
                error_code: (*error_code).to_owned(),
                backoff_until_ms: None,
            });
        }
        out.sort_by(|a, b| {
            a.provider
                .cmp(&b.provider)
                .then_with(|| a.error_code.cmp(&b.error_code))
                .then_with(|| a.backoff_until_ms.cmp(&b.backoff_until_ms))
        });
        out
    }

    fn publish_errors(&self) {
        let snapshot = self.snapshot_errors();
        let mut guard = self
            .shared_errors
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *guard = snapshot;
    }

    fn publish_memory_imports(&self, summary: &MemoryImportSummary) {
        let mut guard = self
            .shared_memory_imports
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *guard = summary.clone();
    }

    fn check_can_run(&self) -> Result<(), CollectError> {
        if self.stop_flag.load(Ordering::Relaxed) || self.writer.halted_reason().is_some() {
            return Err(CollectError::Stopped);
        }
        Ok(())
    }

    fn run_writer_job<T, F>(&self, job: F) -> Result<T, CollectError>
    where
        T: Send + 'static,
        F: FnOnce(&mut TruthStore) -> Result<T, StoreError> + Send + 'static,
    {
        run_writer_job_raw(&self.writer, job)
    }

    fn run_provider_ingest_job<T, F>(
        &self,
        provider: &str,
        expected_root_dir: Option<&str>,
        job: F,
    ) -> Result<ProviderJobOutcome<T>, CollectError>
    where
        T: Send + 'static,
        F: FnOnce(&mut TruthStore) -> Result<T, StoreError> + Send + 'static,
    {
        let provider_owned = provider.to_owned();
        let expected_root_owned = expected_root_dir.map(str::to_owned);
        let rx = self.writer.enqueue(Priority::Low, move |truth| {
            if !truth.is_source_active_with_root(&provider_owned, expected_root_owned.as_deref())? {
                return Ok(ProviderJobOutcome::SkippedDisabled);
            }
            Ok(ProviderJobOutcome::Ran(job(truth)?))
        });
        #[cfg(test)]
        self.test_hooks.notify_after_ingest_enqueued(provider);
        map_writer_result(rx.blocking_recv().unwrap_or(Err(WriterError::JobPanicked)))
    }
}

/// Run a collector writer job for `provider` only if `source_settings` is readable, `provider`
/// is still enabled, and its `root_dir` still matches `expected_root_dir` when the job executes on
/// the writer thread (§8.3, §8.4).
pub(crate) fn run_provider_writer_job<T, F>(
    writer: &WriterHandle,
    provider: &str,
    expected_root_dir: Option<&str>,
    job: F,
) -> Result<ProviderJobOutcome<T>, CollectError>
where
    T: Send + 'static,
    F: FnOnce(&mut TruthStore) -> Result<T, StoreError> + Send + 'static,
{
    let provider_owned = provider.to_owned();
    let expected_root_owned = expected_root_dir.map(str::to_owned);
    run_writer_job_raw(writer, move |truth| {
        if !truth.is_source_active_with_root(&provider_owned, expected_root_owned.as_deref())? {
            return Ok(ProviderJobOutcome::SkippedDisabled);
        }
        Ok(ProviderJobOutcome::Ran(job(truth)?))
    })
}

fn run_writer_job_raw<T, F>(writer: &WriterHandle, job: F) -> Result<T, CollectError>
where
    T: Send + 'static,
    F: FnOnce(&mut TruthStore) -> Result<T, StoreError> + Send + 'static,
{
    map_writer_result(writer.run_blocking(Priority::Low, job))
}

fn map_writer_result<T>(res: Result<T, WriterError>) -> Result<T, CollectError> {
    match res {
        Ok(val) => Ok(val),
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

/// Run the work on one source or session, so that bad data there fails only that work.
///
/// The inner error is a code for `status`. The outer one ends the round.
pub(crate) fn contain<T>(
    work: impl FnOnce() -> Result<T, CollectError>,
) -> Result<Result<T, &'static str>, CollectError> {
    match catch_unwind(AssertUnwindSafe(work)) {
        Ok(Ok(done)) => Ok(Ok(done)),
        Ok(Err(CollectError::Store(err))) if err.concerns_only_the_data() => {
            Ok(Err("rejected_by_store"))
        }
        Ok(Err(err)) => Err(err),
        Err(_) => Ok(Err("collector_panicked")),
    }
}

enum SourceIngestStatus {
    Done { batches: usize },
    Disabled,
    Deferred,
    ConflictAbandoned,
    Failed { code: &'static str },
}

enum SourceAttempt {
    Finished(SourceIngestStatus),
    Conflict { batches: usize },
}

enum SessionAttributionStep {
    Updated,
    Skipped,
    T3Unavailable,
}

struct LiveT3Inputs {
    messages: Vec<siltbed_core::t3::T3Message>,
    t3_session: Option<T3Session>,
    own_thread_ids: Vec<String>,
    unplaced_thread_ids: Arc<[String]>,
    sig: T3FileSig,
}

struct ReparsedSession {
    events: Vec<NormalizedEvent>,
    source_indices: Vec<usize>,
    source_metas: Vec<Option<SessionMeta>>,
    over_budget: bool,
}

struct DiscoveredWithMeta {
    source: DiscoveredSource,
    mtime_ns: Option<i64>,
}

fn check_custom_root_dir(dir: &Path) -> Result<PathBuf, &'static str> {
    match fs::metadata(dir) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Err("root_dir_not_a_dir"),
        Err(err) if err.kind() == ErrorKind::NotFound => return Err("root_dir_missing"),
        Err(err) if err.kind() == ErrorKind::PermissionDenied => {
            return Err("root_dir_unreadable");
        }
        Err(_) => return Err("root_dir_io_error"),
    }
    match fs::read_dir(dir) {
        Ok(_) => Ok(fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf())),
        Err(err) if err.kind() == ErrorKind::PermissionDenied => Err("root_dir_unreadable"),
        Err(err) if err.kind() == ErrorKind::NotFound => Err("root_dir_missing"),
        Err(_) => Err("root_dir_io_error"),
    }
}

fn discover_enabled_sources(
    resolved_homes: &VendorHomes,
    settings: &[SourceSetting],
    root_dir_errors: &mut HashMap<String, &'static str>,
) -> (Vec<DiscoveredWithMeta>, Option<PathBuf>) {
    let mut items = Vec::new();
    let mut seen_locators: HashSet<(String, String)> = HashSet::new();
    let mut claude_effective_root: Option<PathBuf> = None;

    for desc in SOURCES {
        let setting = settings.iter().find(|s| s.provider == desc.provider_id);
        let enabled = setting.is_none_or(|s| s.enabled);
        if !enabled {
            root_dir_errors.remove(desc.provider_id);
            continue;
        }

        let custom_root = setting.and_then(|s| s.root_dir.as_deref());
        let mut discoveries = Vec::new();
        if let Some(custom) = custom_root {
            match check_custom_root_dir(Path::new(custom)) {
                Ok(dir) => {
                    root_dir_errors.remove(desc.provider_id);
                    if desc.provider_id == "claude_code" {
                        claude_effective_root = Some(dir.clone());
                    }
                    discoveries.push(desc.adapter.discover(&dir));
                }
                Err(code) => {
                    warn!(
                        code,
                        provider = desc.provider_id,
                        "configured custom source root directory is unavailable; not falling back to default"
                    );
                    root_dir_errors.insert(desc.provider_id.to_owned(), code);
                    continue;
                }
            }
        } else {
            root_dir_errors.remove(desc.provider_id);
            if let Some(default_dir) = resolved_homes.root_for(desc.provider_id) {
                if desc.provider_id == "claude_code" {
                    claude_effective_root = Some(default_dir.to_path_buf());
                }
                discoveries.push(desc.adapter.discover(default_dir));
            }
            if let Some(t3_dir) = resolved_homes.t3.as_deref() {
                discoveries.push(desc.adapter.discover_t3_hosted(t3_dir));
            }
        }

        for discovery in discoveries {
            for source in discovery.sources {
                if !seen_locators.insert((source.provider.to_owned(), source.locator.clone())) {
                    continue;
                }
                let mtime_ns = stat_regular_file(&source.path).ok().map(|f| f.mtime_ns);
                items.push(DiscoveredWithMeta { source, mtime_ns });
            }
        }
    }

    sort_sources_by_mtime_desc(&mut items, |item| SourceOrderKey {
        provider: item.source.provider,
        locator: &item.source.locator,
        mtime_ns: item.mtime_ns,
    });
    (items, claude_effective_root)
}

fn adapter_for_provider(provider: &str) -> Result<&'static dyn TranscriptAdapter, CollectError> {
    find_source(provider)
        .map(|desc| desc.adapter)
        .ok_or(CollectError::Store(StoreError::CorruptData {
            context: "unknown_source_provider",
        }))
}

fn lookup_t3_session<'a>(
    sessions: &'a T3Sessions,
    provider: &str,
    native_session_id: &str,
) -> Option<&'a T3Session> {
    sessions
        .sessions
        .binary_search_by(|s| {
            s.provider
                .as_str()
                .cmp(provider)
                .then_with(|| s.native_session_id.as_str().cmp(native_session_id))
        })
        .ok()
        .and_then(|idx| sessions.sessions.get(idx))
}

fn collect_own_t3_sessions<'a>(
    t3_sessions: &'a T3Sessions,
    provider: &str,
    native_session_id: &str,
    ancestor_ids: &[String],
) -> Vec<&'a T3Session> {
    let mut own = Vec::new();
    if let Some(self_session) = lookup_t3_session(t3_sessions, provider, native_session_id) {
        own.push(self_session);
    }
    for ancestor in ancestor_ids {
        if let Some(anc_session) = lookup_t3_session(t3_sessions, provider, ancestor) {
            own.push(anc_session);
        }
    }
    own.sort_by(|a, b| {
        a.provider
            .cmp(&b.provider)
            .then_with(|| a.native_session_id.cmp(&b.native_session_id))
    });
    own.dedup_by(|a, b| a.provider == b.provider && a.native_session_id == b.native_session_id);
    own
}

fn session_input_from_meta(meta: SessionMeta, t3_session: Option<&T3Session>) -> SessionInput {
    let vendor_meta = (!meta.vendor_meta.is_empty()).then(|| meta.vendor_meta.into());
    let log_parent = meta
        .parent_native_session_id
        .filter(|s| !s.trim().is_empty());
    let (parent_native_session_id, parent_from_t3) = match log_parent {
        Some(parent) => (Some(parent), false),
        None => match t3_session
            .and_then(|s| s.parent_native_session_id.as_deref())
            .filter(|p| !p.trim().is_empty() && *p != meta.native_session_id.as_str())
        {
            Some(parent) => (Some(parent.to_owned()), true),
            None => (None, false),
        },
    };
    SessionInput {
        native_session_id: meta.native_session_id,
        project_id: None,
        parent_native_session_id,
        parent_from_t3,
        title: meta.title,
        cwd: meta.cwd,
        vendor_meta,
        started_at: meta.started_at,
        last_event_at: meta.last_event_at,
    }
}

fn resolve_and_attach_project(
    truth: &mut TruthStore,
    batch: &mut IngestBatch,
    project_identity: Option<&ProjectIdentity>,
    now_ms: i64,
) -> Result<(), StoreError> {
    let Some(identity) = project_identity else {
        return Ok(());
    };
    let Some(session) = batch.sessions.first() else {
        return Ok(());
    };
    if truth.is_session_tombstoned(&batch.provider, &session.native_session_id)? {
        return Ok(());
    }
    if let EnsureProjectOutcome::Resolved(report) = truth.ensure_project(identity, now_ms)?
        && let Some(session) = batch.sessions.first_mut()
    {
        session.project_id = Some(report.project_id);
    }
    Ok(())
}

enum FileStatError {
    NotFound,
    Other(&'static str),
}

fn stat_regular_file(path: &Path) -> Result<SourceFile, FileStatError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if !meta.is_file() {
                return Err(FileStatError::Other("not_a_file"));
            }
            Ok(source_file_from_meta(&meta))
        }
        Err(err) if err.kind() == ErrorKind::NotFound => Err(FileStatError::NotFound),
        Err(err) if err.kind() == ErrorKind::PermissionDenied => {
            Err(FileStatError::Other("permission_denied"))
        }
        Err(_) => Err(FileStatError::Other("io_error")),
    }
}

fn stat_t3_db(db_path: &Path) -> T3FileSig {
    let wal_path = sidecar_path(db_path, "-wal");
    T3FileSig {
        main: stat_file_sig(db_path),
        wal: stat_file_sig(&wal_path),
    }
}

fn sidecar_path(base: &Path, suffix: &str) -> PathBuf {
    let mut os = base.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn stat_file_sig(path: &Path) -> Option<FileSig> {
    let meta = fs::metadata(path).ok()?;
    let sf = source_file_from_meta(&meta);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(FileSig {
            len: sf.len,
            mtime_ns: sf.mtime_ns,
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }
    #[cfg(not(unix))]
    {
        Some(FileSig {
            len: sf.len,
            mtime_ns: sf.mtime_ns,
        })
    }
}

#[cfg(unix)]
fn source_file_from_meta(meta: &fs::Metadata) -> SourceFile {
    use std::os::unix::fs::MetadataExt;
    let mtime_ns = meta
        .mtime()
        .saturating_mul(1_000_000_000)
        .saturating_add(meta.mtime_nsec());
    SourceFile {
        len: meta.len(),
        mtime_ns,
    }
}

#[cfg(not(unix))]
fn source_file_from_meta(meta: &fs::Metadata) -> SourceFile {
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|d| i64::try_from(d.as_nanos()).ok())
        .unwrap_or(0);
    SourceFile {
        len: meta.len(),
        mtime_ns,
    }
}

fn error_code_for_adapter(err: &AdapterError) -> &'static str {
    match err {
        AdapterError::NotAFile => "not_a_file",
        AdapterError::Io(io_err) => match io_err.kind() {
            ErrorKind::PermissionDenied => "permission_denied",
            ErrorKind::NotFound => "not_found",
            _ => "io_error",
        },
    }
}

fn log_t3_unavailable(err: T3Unavailable) {
    let code = match err {
        T3Unavailable::NotInstalled => "t3_not_installed",
        T3Unavailable::SchemaMismatch => "t3_schema_mismatch",
        T3Unavailable::Busy => "t3_busy",
        T3Unavailable::Failed => "t3_failed",
    };
    if err != T3Unavailable::NotInstalled {
        warn!(code, "T3 database unavailable; skipping attribution");
    }
}

fn reflect_kind_for_provider(provider: &str) -> Option<ReflectEngineKind> {
    match provider {
        "claude_code" => Some(ReflectEngineKind::ClaudeCode),
        "codex" => Some(ReflectEngineKind::Codex),
        _ => None,
    }
}

const MAX_CWD_SCAN_BYTES: u64 = 64 * 1024 * 1024;
const MAX_CWD_LINE_BYTES: usize = 16 * 1024 * 1024;

#[derive(Deserialize)]
struct CwdProbeLine {
    cwd: Option<String>,
    payload: Option<CwdProbePayload>,
}

#[derive(Deserialize)]
struct CwdProbePayload {
    cwd: Option<String>,
}

/// Stream a JSONL (or `.jsonl.zst`) transcript looking for any top-level `cwd` or `payload.cwd`
/// inside `reflect_run_dir`, bounded by [`MAX_CWD_SCAN_BYTES`].
fn file_contains_reflect_run_cwd(path: &Path, reflect_run_dir: &str) -> bool {
    let Ok(file) = fs::File::open(path) else {
        return false;
    };
    let is_zst = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("zst"));
    if is_zst {
        let Ok(decoder) = zstd::stream::read::Decoder::new(file) else {
            return false;
        };
        scan_reader_for_reflect_cwd(decoder.take(MAX_CWD_SCAN_BYTES), reflect_run_dir)
    } else {
        scan_reader_for_reflect_cwd(file.take(MAX_CWD_SCAN_BYTES), reflect_run_dir)
    }
}

fn scan_reader_for_reflect_cwd<R: Read>(reader: R, reflect_run_dir: &str) -> bool {
    let mut buf_reader = BufReader::new(reader);
    let mut line_buf = Vec::new();
    loop {
        line_buf.clear();
        match read_bounded_line(&mut buf_reader, &mut line_buf, MAX_CWD_LINE_BYTES) {
            Ok(0) | Err(_) => return false,
            Ok(_) => {
                if !line_buf.windows(5).any(|w| w == b"\"cwd\"") {
                    continue;
                }
                let Ok(probe) = serde_json::from_slice::<CwdProbeLine>(&line_buf) else {
                    continue;
                };
                if let Some(cwd) = probe.cwd.as_deref()
                    && is_cwd_inside_reflect_run_dir_path(cwd, reflect_run_dir)
                {
                    return true;
                }
                if let Some(cwd) = probe.payload.and_then(|p| p.cwd)
                    && is_cwd_inside_reflect_run_dir_path(&cwd, reflect_run_dir)
                {
                    return true;
                }
            }
        }
    }
}

fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    out: &mut Vec<u8>,
    max_bytes: usize,
) -> io::Result<usize> {
    let mut total = 0usize;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(total);
        }
        if let Some(nl) = available.iter().position(|&b| b == b'\n') {
            let take = nl + 1;
            if out.len() + take <= max_bytes {
                out.extend_from_slice(&available[..nl]);
            }
            reader.consume(take);
            total += take;
            return Ok(total);
        }
        let len = available.len();
        if out.len() + len <= max_bytes {
            out.extend_from_slice(available);
        }
        reader.consume(len);
        total += len;
    }
}
