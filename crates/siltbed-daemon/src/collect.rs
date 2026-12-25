//! The collector thread: finds transcripts, parses them, and hands them to the writer (§3.13).

mod claude_memory;
mod logic;
mod round;
#[cfg(test)]
mod tests;
mod watch;

use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use siltbed_adapters::{ParseLimits, VendorHomes};
use siltbed_core::api::human::{MemoryImportSummary, ScanReport, SourceErrorBrief};
use siltbed_core::paths::SiltbedPaths;
use siltbed_store::{StoreError, TruthStore};
use thiserror::Error;
use tokio::sync::oneshot;
use tracing::{error, warn};

use crate::clock::Clock;
use crate::collect::logic::next_auto_round_deadline;
use crate::collect::round::CollectorRunner;
use crate::collect::watch::DirWatcher;
use crate::writer::WriterHandle;

pub struct CollectorConfig {
    pub paths: SiltbedPaths,
    /// The user's home directory. It never stands for a project.
    pub home: Option<PathBuf>,
    pub homes: VendorHomes,
    pub clock: Clock,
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

/// Talks to the collector thread. Cheap to clone.
#[derive(Clone)]
pub struct CollectorHandle {
    shared: Arc<Shared>,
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
    spawn_with_limits(config, writer, ParseLimits::default())
}

pub(crate) fn spawn_with_limits(
    config: CollectorConfig,
    writer: WriterHandle,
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

    let mut runner = CollectorRunner::new(
        ro_truth,
        writer,
        config.home,
        config.homes,
        config.clock,
        limits,
        stop_flag,
        source_errors,
        memory_imports,
    );

    // Register initial directory watches before returning so edits right after `spawn()` are caught.
    let dirty_shared = Arc::clone(&shared);
    let mut watcher = DirWatcher::new(Arc::new(move || dirty_shared.mark_fs_dirty()));
    watcher.ensure_watches(&runner.resolved_homes());

    let thread_shared = Arc::clone(&shared);
    let thread = thread::Builder::new()
        .name("collector".into())
        .spawn(move || run_loop(&thread_shared, &mut runner, &mut watcher))
        .map_err(|err: io::Error| CollectError::Store(StoreError::Io(err)))?;

    let handle = CollectorHandle {
        shared: Arc::clone(&shared),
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
        if !state.pending_scans.is_empty() {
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

fn run_loop(shared: &Shared, runner: &mut CollectorRunner, watcher: &mut DirWatcher) {
    let _guard = StopGuard(shared);
    let mut last_round_end: Option<Instant> = None;

    loop {
        let waiters = match wait_for_next_round(shared, last_round_end) {
            WakeAction::Run { waiters } => waiters,
            WakeAction::Stop => break,
        };

        watcher.ensure_watches(&runner.resolved_homes());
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
