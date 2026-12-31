//! The collector thread: finds transcripts, parses them, and hands them to the writer (§3.13, §8).

mod claude_memory;
mod logic;
mod round;
#[cfg(test)]
mod tests;
mod watch;

use std::collections::HashSet;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use siltbed_adapters::{ParseLimits, VendorHomes};
use siltbed_core::api::human::{MemoryImportSummary, ScanReport, SourceErrorBrief, SourceSetting};
use siltbed_core::paths::SiltbedPaths;
use siltbed_core::reflect::ReflectEngineKind;
use siltbed_store::{StoreError, TruthStore};
use thiserror::Error;
use tokio::sync::oneshot;
use tracing::{error, warn};

use crate::clock::Clock;
use crate::collect::logic::next_auto_round_deadline;
use crate::collect::round::{CollectorRunner, watch_dirs_for_settings};
use crate::collect::watch::DirWatcher;
use crate::writer::WriterHandle;

pub struct CollectorConfig {
    pub paths: SiltbedPaths,
    /// The user's home directory. It never stands for a project.
    pub home: Option<PathBuf>,
    pub homes: VendorHomes,
    pub clock: Clock,
}

/// Callbacks connecting collector events to the background reflection worker (§10.4, §10.5).
#[derive(Clone, Default)]
pub struct ReflectCollectorHooks {
    /// Invoked after every completed collection round.
    pub on_round_end: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Invoked once when an ignored transcript under `<root>/run/reflect/` is encountered.
    pub on_session_left_behind: Option<Arc<dyn Fn(ReflectEngineKind) + Send + Sync>>,
}

#[derive(Debug, Error)]
pub enum CollectError {
    #[error(transparent)]
    Store(#[from] StoreError),
    /// The collector is stopping, or the writer no longer accepts jobs.
    #[error("the collector has stopped")]
    Stopped,
}

type ScanWaiter = oneshot::Sender<Result<ScanReport, CollectError>>;

#[derive(Default)]
struct LoopState {
    stopping: bool,
    stopped: bool,
    immediate_round: bool,
    first_dirty: Option<Instant>,
    last_dirty: Option<Instant>,
    pending_scans: Vec<ScanWaiter>,
}

struct Shared {
    state: Mutex<LoopState>,
    wake: Condvar,
    stop_flag: Arc<AtomicBool>,
    source_errors: Arc<Mutex<Vec<SourceErrorBrief>>>,
    memory_imports: Arc<Mutex<MemoryImportSummary>>,
}

impl Shared {
    fn lock_state(&self) -> MutexGuard<'_, LoopState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn mark_fs_dirty(&self) {
        let mut state = self.lock_state();
        if state.stopping || state.stopped {
            return;
        }
        let now = Instant::now();
        state.first_dirty.get_or_insert(now);
        state.last_dirty = Some(now);
        drop(state);
        self.wake.notify_one();
    }

    fn mark_stopped(&self) {
        let mut state = self.lock_state();
        state.stopped = true;
        let waiters = std::mem::take(&mut state.pending_scans);
        drop(state);
        for waiter in waiters {
            let _ = waiter.send(Err(CollectError::Stopped));
        }
    }
}

/// Marks the collector as stopped however its thread ends. Otherwise a scan requested after a panic
/// would wait forever.
struct StopGuard<'a>(&'a Shared);

impl Drop for StopGuard<'_> {
    fn drop(&mut self) {
        self.0.mark_stopped();
    }
}

/// Deterministic test hooks for proving concurrency invariants (§8.6) without sleeps.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct CollectorTestHooks {
    pub(crate) before_ingest_write: Mutex<Option<BeforeWriteBarrier>>,
    pub(crate) after_ingest_enqueued: Mutex<Option<(&'static str, std::sync::mpsc::Sender<()>)>>,
    pub(crate) after_sync_settings_read: Mutex<Option<SyncSettingsBarrier>>,
}

#[cfg(test)]
pub(crate) struct BeforeWriteBarrier {
    pub(crate) provider: &'static str,
    pub(crate) entered: std::sync::mpsc::Sender<()>,
    pub(crate) release: std::sync::mpsc::Receiver<()>,
}

#[cfg(test)]
pub(crate) struct SyncSettingsBarrier {
    pub(crate) entered: std::sync::mpsc::Sender<()>,
    pub(crate) release: std::sync::mpsc::Receiver<()>,
}

#[cfg(test)]
impl CollectorTestHooks {
    pub(crate) fn arm_after_sync_settings_read(
        &self,
    ) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *self
            .after_sync_settings_read
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(SyncSettingsBarrier {
            entered: entered_tx,
            release: release_rx,
        });
        (entered_rx, release_tx)
    }

    pub(crate) fn pause_after_sync_settings_read(&self) {
        let barrier = self
            .after_sync_settings_read
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(b) = barrier {
            let _ = b.entered.send(());
            let _ = b.release.recv();
        }
    }

    pub(crate) fn arm_before_ingest_write(
        &self,
        provider: &'static str,
    ) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *self
            .before_ingest_write
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(BeforeWriteBarrier {
            provider,
            entered: entered_tx,
            release: release_rx,
        });
        (entered_rx, release_tx)
    }

    pub(crate) fn pause_before_ingest_write(&self, provider: &str) {
        let barrier = {
            let mut guard = self
                .before_ingest_write
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if guard.as_ref().is_some_and(|b| b.provider == provider) {
                guard.take()
            } else {
                None
            }
        };
        if let Some(b) = barrier {
            let _ = b.entered.send(());
            let _ = b.release.recv();
        }
    }

    pub(crate) fn arm_after_ingest_enqueued(
        &self,
        provider: &'static str,
    ) -> std::sync::mpsc::Receiver<()> {
        let (tx, rx) = std::sync::mpsc::channel();
        *self
            .after_ingest_enqueued
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some((provider, tx));
        rx
    }

    pub(crate) fn notify_after_ingest_enqueued(&self, provider: &str) {
        let tx = {
            let mut guard = self
                .after_ingest_enqueued
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if guard.as_ref().is_some_and(|(p, _)| *p == provider) {
                guard.take().map(|(_, tx)| tx)
            } else {
                None
            }
        };
        if let Some(tx) = tx {
            let _ = tx.send(());
        }
    }
}

/// Talks to the collector thread. Cheap to clone.
#[derive(Clone)]
pub struct CollectorHandle {
    shared: Arc<Shared>,
    watcher: Arc<Mutex<DirWatcher>>,
    default_homes: VendorHomes,
    #[cfg(test)]
    test_hooks: Arc<CollectorTestHooks>,
}

/// Joins the collector thread. Shut it down before the writer.
pub struct CollectorThread {
    shared: Arc<Shared>,
    thread: JoinHandle<()>,
}

pub fn spawn(
    config: CollectorConfig,
    writer: WriterHandle,
) -> Result<(CollectorHandle, CollectorThread), CollectError> {
    spawn_with_hooks_and_limits(
        config,
        writer,
        ReflectCollectorHooks::default(),
        ParseLimits::default(),
    )
}

pub fn spawn_with_reflect_hooks(
    config: CollectorConfig,
    writer: WriterHandle,
    reflect_hooks: ReflectCollectorHooks,
) -> Result<(CollectorHandle, CollectorThread), CollectError> {
    spawn_with_hooks_and_limits(config, writer, reflect_hooks, ParseLimits::default())
}

#[cfg(test)]
pub(crate) fn spawn_with_limits(
    config: CollectorConfig,
    writer: WriterHandle,
    limits: ParseLimits,
) -> Result<(CollectorHandle, CollectorThread), CollectError> {
    spawn_with_hooks_and_limits(config, writer, ReflectCollectorHooks::default(), limits)
}

fn spawn_with_hooks_and_limits(
    config: CollectorConfig,
    writer: WriterHandle,
    reflect_hooks: ReflectCollectorHooks,
    limits: ParseLimits,
) -> Result<(CollectorHandle, CollectorThread), CollectError> {
    let ro_truth = TruthStore::open_read_only(&config.paths.store_db())?;
    let stop_flag = Arc::new(AtomicBool::new(false));
    let source_errors = Arc::new(Mutex::new(Vec::new()));
    let memory_imports = Arc::new(Mutex::new(MemoryImportSummary::default()));
    let shared = Arc::new(Shared {
        state: Mutex::new(LoopState::default()),
        wake: Condvar::new(),
        stop_flag: Arc::clone(&stop_flag),
        source_errors: Arc::clone(&source_errors),
        memory_imports: Arc::clone(&memory_imports),
    });

    let dirty_shared = Arc::clone(&shared);
    let watcher = Arc::new(Mutex::new(DirWatcher::new(Arc::new(move || {
        dirty_shared.mark_fs_dirty();
    }))));

    let default_homes = config.homes.clone();
    #[cfg(test)]
    let test_hooks = Arc::new(CollectorTestHooks::default());

    let mut runner = CollectorRunner::new(
        ro_truth,
        writer,
        &config.paths,
        config.home,
        config.homes,
        config.clock,
        limits,
        stop_flag,
        source_errors,
        memory_imports,
        Arc::clone(&watcher),
        reflect_hooks,
        #[cfg(test)]
        Arc::clone(&test_hooks),
    );

    // Register initial directory watches from `store.db` before returning so edits right after
    // `spawn()` are caught; if `source_settings` is unreadable, watch nothing (fail closed, §8.2).
    if runner.sync_watches_from_truth().is_err() {
        warn!(
            code = "source_settings_unreadable",
            "failed to read source_settings at collector startup; watching no source directories"
        );
    }

    let thread_shared = Arc::clone(&shared);
    let thread = thread::Builder::new()
        .name("collector".into())
        .spawn(move || run_loop(&thread_shared, &mut runner))
        .map_err(|err: io::Error| CollectError::Store(StoreError::Io(err)))?;

    let handle = CollectorHandle {
        shared: Arc::clone(&shared),
        watcher,
        default_homes,
        #[cfg(test)]
        test_hooks,
    };
    let collector_thread = CollectorThread { shared, thread };
    Ok((handle, collector_thread))
}

impl CollectorHandle {
    /// Run one round now and wait for it.
    pub async fn scan(&self) -> Result<ScanReport, CollectError> {
        let (tx, rx) = oneshot::channel();
        {
            let mut state = self.shared.lock_state();
            if state.stopping || state.stopped {
                return Err(CollectError::Stopped);
            }
            state.pending_scans.push(tx);
        }
        self.shared.wake.notify_one();
        rx.await.unwrap_or(Err(CollectError::Stopped))
    }

    /// Rebuild directory watches immediately after `source_settings` changed in `store.db`, drop
    /// cached errors for disabled providers, and wake the collector thread (§8.3, §8.4).
    ///
    /// When `trigger_round` is `true` (enable, set-dir, reset-dir on an enabled source), the
    /// collector runs a round immediately without waiting for debounce or reconcile intervals.
    pub fn notify_settings_changed(&self, settings: &[SourceSetting], trigger_round: bool) {
        let targets = watch_dirs_for_settings(&self.default_homes, settings);
        {
            let mut watcher = self.watcher.lock().unwrap_or_else(PoisonError::into_inner);
            watcher.ensure_watches(&targets);
        }
        {
            let enabled: HashSet<&str> = settings
                .iter()
                .filter(|s| s.enabled)
                .map(|s| s.provider.as_str())
                .collect();
            let mut errors = self
                .shared
                .source_errors
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            errors.retain(|e| enabled.contains(e.provider.as_str()));
        }
        {
            let mut state = self.shared.lock_state();
            if !state.stopping && !state.stopped && trigger_round {
                state.immediate_round = true;
            }
        }
        self.shared.wake.notify_one();
    }

    /// Sources that failed and are being retried later.
    pub fn source_errors(&self) -> Vec<SourceErrorBrief> {
        self.shared
            .source_errors
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Summary of external memory-file imports from the most recent collection round (§2.3).
    pub fn memory_imports(&self) -> MemoryImportSummary {
        self.shared
            .memory_imports
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    #[cfg(test)]
    pub(crate) fn watched_dirs(&self) -> HashSet<PathBuf> {
        self.watcher
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .watched_dirs()
    }

    #[cfg(test)]
    pub(crate) fn test_hooks(&self) -> &Arc<CollectorTestHooks> {
        &self.test_hooks
    }
}

impl CollectorThread {
    /// Stop after the current batch.
    pub fn shut_down(self) {
        self.shared.stop_flag.store(true, Ordering::Relaxed);
        let waiters = {
            let mut state = self.shared.lock_state();
            state.stopping = true;
            std::mem::take(&mut state.pending_scans)
        };
        self.shared.wake.notify_one();
        for waiter in waiters {
            let _ = waiter.send(Err(CollectError::Stopped));
        }
        if self.thread.join().is_err() {
            error!(
                code = "collector_thread_panicked",
                "the collector thread panicked"
            );
        }
    }
}

enum WakeAction {
    Run { waiters: Vec<ScanWaiter> },
    Stop,
}

fn wait_for_next_round(shared: &Shared, last_round_end: Option<Instant>) -> WakeAction {
    let mut state = shared.lock_state();
    loop {
        if state.stopping {
            return WakeAction::Stop;
        }
        if !state.pending_scans.is_empty() || state.immediate_round {
            state.immediate_round = false;
            state.first_dirty = None;
            state.last_dirty = None;
            let waiters = std::mem::take(&mut state.pending_scans);
            return WakeAction::Run { waiters };
        }
        let deadline =
            next_auto_round_deadline(last_round_end, state.first_dirty, state.last_dirty);
        let Some(deadline) = deadline else {
            state.first_dirty = None;
            state.last_dirty = None;
            return WakeAction::Run {
                waiters: Vec::new(),
            };
        };
        let now = Instant::now();
        if now >= deadline {
            state.first_dirty = None;
            state.last_dirty = None;
            return WakeAction::Run {
                waiters: Vec::new(),
            };
        }
        let wait_for = deadline.saturating_duration_since(now);
        let (guard, _) = shared
            .wake
            .wait_timeout(state, wait_for)
            .unwrap_or_else(PoisonError::into_inner);
        state = guard;
    }
}

fn run_loop(shared: &Shared, runner: &mut CollectorRunner) {
    let _guard = StopGuard(shared);
    let mut last_round_end: Option<Instant> = None;

    loop {
        let waiters = match wait_for_next_round(shared, last_round_end) {
            WakeAction::Run { waiters } => waiters,
            WakeAction::Stop => break,
        };

        let outcome = runner.run_round();
        last_round_end = Some(Instant::now());

        match outcome {
            Ok(report) => {
                for waiter in waiters {
                    let _ = waiter.send(Ok(report.clone()));
                }
            }
            Err(CollectError::Stopped) => {
                for waiter in waiters {
                    let _ = waiter.send(Err(CollectError::Stopped));
                }
                break;
            }
            Err(CollectError::Store(err)) => {
                warn!(
                    code = "collector_round_store_error",
                    "collection round failed with store error"
                );
                let mut iter = waiters.into_iter();
                if let Some(first) = iter.next() {
                    let _ = first.send(Err(CollectError::Store(err)));
                }
                for rest in iter {
                    let _ = rest.send(Err(CollectError::Store(StoreError::CorruptData {
                        context: "collector_round_failed",
                    })));
                }
            }
        }
    }
}
