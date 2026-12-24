//! Dedicated indexer thread owning the sole writable [`IndexStore`] (§3.13).
//!
//! Lock ordering invariant (§3.13): `maintenance_lock -> writer job -> index_lock`.
//! The indexer thread NEVER acquires `maintenance_lock` and NEVER enqueues writer jobs while
//! holding `index_lock`.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use siltbed_core::paths::SiltbedPaths;
use siltbed_store::{IndexOpenOutcome, IndexStore, StoreError, StoreIdentity, TruthStore};
use tokio::sync::watch;
use tokio::task::JoinHandle as TokioJoinHandle;
use tracing::{error, info, warn};

use crate::error::store_error_code;
use crate::readers::{ReaderPool, index_file_id};
use crate::writer::WriterHandle;

/// Snapshot of index readiness and catch-up progress published to API handlers.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct IndexProgress {
    pub(crate) ready: bool,
    pub(crate) applied_seq: Option<i64>,
    pub(crate) generation: u64,
}

struct IndexSlot {
    store: Option<IndexStore>,
    #[cfg(unix)]
    file_id: Option<(u64, u64)>,
}

#[derive(Default)]
struct WakeState {
    dirty: bool,
    reopen_requested: bool,
    closing: bool,
}

struct Shared {
    paths: SiltbedPaths,
    identity: StoreIdentity,
    readers: ReaderPool,
    writer: WriterHandle,
    retry_initial: Duration,
    retry_max: Duration,
    index: Mutex<IndexSlot>,
    wake_state: Mutex<WakeState>,
    wake_cv: Condvar,
    generation: AtomicU64,
    progress_tx: watch::Sender<IndexProgress>,
}

impl Shared {
    fn publish(&self, ready: bool, applied_seq: Option<i64>, generation: u64) {
        let next = IndexProgress {
            ready,
            applied_seq,
            generation,
        };
        let _ = self.progress_tx.send_if_modified(|cur| {
            let changed = *cur != next;
            *cur = next;
            changed
        });
    }

    fn bump_generation(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::AcqRel) + 1
    }

    fn current_generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    fn wake(&self, change: impl FnOnce(&mut WakeState)) {
        change(
            &mut self
                .wake_state
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        self.wake_cv.notify_one();
    }
}

/// Cloneable handle used by HTTP handlers and purge cleanup to inspect or borrow the index.
#[derive(Clone)]
pub(crate) struct IndexHandle {
    shared: Arc<Shared>,
}

/// Owns the indexer OS thread and its `writer.changes()` bridge task.
pub(crate) struct IndexThread {
    shared: Arc<Shared>,
    watcher_task: TokioJoinHandle<()>,
    thread: JoinHandle<()>,
}

/// Start the indexer thread and subscribe it to `writer.changes()`.
///
/// Returns immediately without waiting for `IndexStore::open` or initial catch-up (§3.13).
pub(crate) fn spawn(
    paths: SiltbedPaths,
    identity: StoreIdentity,
    readers: ReaderPool,
    writer: &WriterHandle,
    retry_initial: Duration,
    retry_max: Duration,
) -> Result<(IndexHandle, IndexThread), std::io::Error> {
    let (progress_tx, _) = watch::channel(IndexProgress::default());
    let shared = Arc::new(Shared {
        paths,
        identity,
        readers,
        writer: writer.clone(),
        retry_initial,
        retry_max: retry_max.max(retry_initial),
        index: Mutex::new(IndexSlot {
            store: None,
            #[cfg(unix)]
            file_id: None,
        }),
        wake_state: Mutex::new(WakeState::default()),
        wake_cv: Condvar::new(),
        generation: AtomicU64::new(0),
        progress_tx,
    });

    let thread_shared = Arc::clone(&shared);
    let thread = thread::Builder::new()
        .name("indexer".into())
        .spawn(move || run_indexer(&thread_shared))?;

    let mut changes_rx = writer.changes();
    let watch_shared = Arc::clone(&shared);
    let watcher_task = tokio::spawn(async move {
        while changes_rx.changed().await.is_ok() {
            watch_shared.wake(|wake| wake.dirty = true);
        }
    });

    let handle = IndexHandle {
        shared: Arc::clone(&shared),
    };
    let owner = IndexThread {
        shared,
        watcher_task,
        thread,
    };
    Ok((handle, owner))
}

impl IndexHandle {
    pub(crate) fn progress(&self) -> IndexProgress {
        *self.shared.progress_tx.borrow()
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<IndexProgress> {
        self.shared.progress_tx.subscribe()
    }

    /// Wait up to `timeout` for the index to catch up to `target_seq` (§3.14).
    ///
    /// Returns `None` immediately if the index is not ready.
    pub(crate) async fn wait_for_seq(
        &self,
        target_seq: i64,
        timeout: Duration,
    ) -> Option<IndexProgress> {
        let mut rx = self.shared.progress_tx.subscribe();
        let current = *rx.borrow();
        if !current.ready {
            return None;
        }
        if target_seq <= 0 || current.applied_seq.is_some_and(|seq| seq >= target_seq) {
            return Some(current);
        }

        let _ = tokio::time::timeout(timeout, async {
            let _ = rx
                .wait_for(|p| !p.ready || p.applied_seq.is_some_and(|seq| seq >= target_seq))
                .await;
        })
        .await;

        let after = *rx.borrow();
        after.ready.then_some(after)
    }

    /// Borrow the writable `IndexStore` under `index_lock` for `finish_purge` (§3.13).
    ///
    /// Must only be called from a writer job while holding `maintenance_lock` so lock order
    /// remains `maintenance_lock -> writer job -> index_lock`.
    pub(crate) fn borrow_for_cleanup<T, F>(&self, f: F) -> T
    where
        F: FnOnce(&mut Option<IndexStore>) -> T,
    {
        self.shared.readers.drop_idle_indexes();
        let mut slot = self
            .shared
            .index
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let result = f(&mut slot.store);

        #[cfg(unix)]
        {
            slot.file_id = index_file_id(&self.shared.paths);
        }
        let applied_seq = slot.store.as_ref().and_then(|idx| idx.applied_seq().ok());
        let generation = self.shared.bump_generation();
        let ready = slot.store.is_some() && applied_seq.is_some();
        drop(slot);

        self.shared.readers.drop_idle_indexes();
        self.shared.publish(ready, applied_seq, generation);
        result
    }

    /// Ask the indexer thread to open the index again, after it could not be read.
    pub(crate) fn request_reopen(&self) {
        self.shared.wake(|wake| wake.reopen_requested = true);
    }
}

impl IndexThread {
    pub(crate) fn shut_down(self) {
        self.watcher_task.abort();
        self.shared.wake(|wake| wake.closing = true);
        if self.thread.join().is_err() {
            error!(
                code = "indexer_thread_panicked",
                "the indexer thread panicked"
            );
        }
    }
}

/// Exponential retry delay for failed index open/sync: 1s, 2s, 4s... up to `max` (60s, §3.13).
fn index_retry_delay(failures: u32, initial: Duration, max: Duration) -> Duration {
    let shift = failures.saturating_sub(1).min(30);
    let factor = 1_u32.checked_shl(shift).unwrap_or(u32::MAX);
    initial.saturating_mul(factor).min(max)
}

fn schedule_retry(shared: &Shared, retry_failures: &mut u32) -> Option<Instant> {
    if shared.writer.halted_reason().is_some() {
        return None;
    }
    *retry_failures = retry_failures.saturating_add(1);
    let delay = index_retry_delay(*retry_failures, shared.retry_initial, shared.retry_max);
    Some(Instant::now() + delay)
}

fn run_indexer(shared: &Shared) {
    let mut truth_ro = match TruthStore::open_read_only(&shared.paths.store_db()) {
        Ok(store) => Some(store),
        Err(err) => {
            error!(
                code = store_error_code(&err),
                "indexer failed to open read-only truth store"
            );
            if let Some(reason) = err.corruption() {
                shared.writer.halt(reason);
            }
            None
        }
    };

    let mut retry_failures = 0u32;
    let mut next_retry_at = match truth_ro.as_ref() {
        Some(truth) if open_and_sync_initial(shared, truth) => None,
        _ => schedule_retry(shared, &mut retry_failures),
    };

    loop {
        let (dirty, reopen_requested, retry_due) = {
            let mut wake = shared
                .wake_state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            while !wake.closing && !wake.dirty && !wake.reopen_requested {
                match next_retry_at {
                    None => {
                        wake = shared
                            .wake_cv
                            .wait(wake)
                            .unwrap_or_else(PoisonError::into_inner);
                    }
                    Some(deadline) => {
                        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                            break;
                        };
                        let (next_wake, _) = shared
                            .wake_cv
                            .wait_timeout(wake, rem)
                            .unwrap_or_else(PoisonError::into_inner);
                        wake = next_wake;
                    }
                }
            }
            if wake.closing {
                return;
            }
            let d = std::mem::replace(&mut wake.dirty, false);
            let r = std::mem::replace(&mut wake.reopen_requested, false);
            let due = next_retry_at.is_some_and(|deadline| Instant::now() >= deadline);
            (d, r, due)
        };

        if truth_ro.is_none() {
            match TruthStore::open_read_only(&shared.paths.store_db()) {
                Ok(store) => truth_ro = Some(store),
                Err(err) => {
                    warn!(
                        code = store_error_code(&err),
                        "indexer still cannot open read-only truth store"
                    );
                    if let Some(reason) = err.corruption() {
                        shared.writer.halt(reason);
                    }
                    next_retry_at = schedule_retry(shared, &mut retry_failures);
                    continue;
                }
            }
        }

        if let Some(ref truth) = truth_ro
            && (dirty || reopen_requested || retry_due)
        {
            if sync_index(shared, truth, reopen_requested) {
                retry_failures = 0;
                next_retry_at = None;
            } else {
                next_retry_at = schedule_retry(shared, &mut retry_failures);
            }
        }
    }
}

fn open_and_sync_initial(shared: &Shared, truth: &TruthStore) -> bool {
    let mut slot = shared.index.lock().unwrap_or_else(PoisonError::into_inner);
    match IndexStore::open(&shared.paths, &shared.identity) {
        Ok((mut index, outcome)) => {
            set_index_mode_0600(&shared.paths);
            let sync_res = match outcome {
                IndexOpenOutcome::Recreated { .. } => {
                    index.rebuild(truth).map(|r| (r.applied_seq, true))
                }
                IndexOpenOutcome::Ready => index
                    .catch_up(truth)
                    .map(|r| (r.final_seq, r.rebuilt_from_mismatch)),
            };
            match sync_res {
                Ok((applied_seq, recreated)) => {
                    slot.store = Some(index);
                    #[cfg(unix)]
                    {
                        slot.file_id = index_file_id(&shared.paths);
                    }
                    let generation = shared.bump_generation();
                    drop(slot);
                    if recreated {
                        shared.readers.drop_idle_indexes();
                    }
                    shared.publish(true, Some(applied_seq), generation);
                    info!(applied_seq, recreated, "search index ready");
                    true
                }
                Err(err) => {
                    warn!(
                        code = store_error_code(&err),
                        "initial index synchronization failed"
                    );
                    handle_truth_corruption_if_any(shared, truth, &err);
                    slot.store = None;
                    #[cfg(unix)]
                    {
                        slot.file_id = None;
                    }
                    let generation = shared.current_generation();
                    drop(slot);
                    shared.publish(false, None, generation);
                    false
                }
            }
        }
        Err(err) => {
            warn!(
                code = store_error_code(&err),
                "index open failed; recall will report index_not_ready"
            );
            slot.store = None;
            #[cfg(unix)]
            {
                slot.file_id = None;
            }
            let generation = shared.current_generation();
            drop(slot);
            shared.publish(false, None, generation);
            false
        }
    }
}

fn sync_index(shared: &Shared, truth: &TruthStore, reopen: bool) -> bool {
    let mut slot = shared.index.lock().unwrap_or_else(PoisonError::into_inner);

    let file_changed = {
        #[cfg(unix)]
        {
            slot.store.is_some() && slot.file_id != index_file_id(&shared.paths)
        }
        #[cfg(not(unix))]
        {
            false
        }
    };

    if slot.store.is_none() || file_changed || reopen {
        // Opening checks the integrity of the file and replaces a damaged one.
        slot.store = None;
        #[cfg(unix)]
        {
            slot.file_id = None;
        }
        let gen_before = shared.current_generation();
        shared.publish(false, None, gen_before);
        shared.readers.drop_idle_indexes();
        drop(slot);
        return open_and_sync_initial(shared, truth);
    }

    let catch_up_res = match slot.store.as_mut() {
        Some(index) => index.catch_up(truth),
        None => return false,
    };

    match catch_up_res {
        Ok(report) => {
            let generation = if report.rebuilt_from_mismatch {
                set_index_mode_0600(&shared.paths);
                #[cfg(unix)]
                {
                    slot.file_id = index_file_id(&shared.paths);
                }
                shared.bump_generation()
            } else {
                shared.current_generation()
            };
            drop(slot);
            if report.rebuilt_from_mismatch {
                shared.readers.drop_idle_indexes();
            }
            shared.publish(true, Some(report.final_seq), generation);
            true
        }
        Err(err) => {
            warn!(
                code = store_error_code(&err),
                "index catch_up failed; attempting recovery"
            );
            if handle_truth_corruption_if_any(shared, truth, &err) {
                return false;
            }
            // Drop the damaged handle and try recreating the index from scratch once.
            slot.store = None;
            #[cfg(unix)]
            {
                slot.file_id = None;
            }
            let generation = shared.bump_generation();
            drop(slot);
            shared.readers.drop_idle_indexes();
            shared.publish(false, None, generation);
            open_and_sync_initial(shared, truth)
        }
    }
}

fn handle_truth_corruption_if_any(shared: &Shared, truth: &TruthStore, err: &StoreError) -> bool {
    if let Some(reason) = err.corruption()
        && !matches!(truth.integrity_check(), Ok(true))
    {
        shared.writer.halt(reason);
        return true;
    }
    false
}

#[cfg(unix)]
fn set_index_mode_0600(paths: &SiltbedPaths) {
    use std::os::unix::fs::PermissionsExt;
    let path = paths.index_db();
    if path.exists() {
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
}

#[cfg(not(unix))]
fn set_index_mode_0600(_paths: &SiltbedPaths) {}
