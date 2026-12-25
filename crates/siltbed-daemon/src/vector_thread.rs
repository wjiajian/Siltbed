//! Dedicated background thread computing optional local embeddings (`docs/MODULES_AND_ACCESS.md` §4.5).
//!
//! Lock ordering invariant: `maintenance_lock -> writer job -> index_lock -> vectors_lock`.
//! While holding `vectors_lock`, this thread NEVER acquires any other lock, NEVER enqueues writer
//! jobs, and NEVER runs `split`, `embed`, or `unload`.

use std::collections::hash_map::Entry;
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use siltbed_core::api::human::{EmbeddingState, EmbeddingStatus};
use siltbed_core::embedding::{EmbedKind, EmbedSpec, check_and_normalize};
use siltbed_core::hash::sha256;
use siltbed_core::paths::SiltbedPaths;
use siltbed_embed::catalog::BuiltinModel;
use siltbed_embed::config::{self, EmbeddingChoice};
use siltbed_embed::{EmbedError, Embedder};
use siltbed_store::{
    EntityTexts, EntityVectors, PartVector, StoreError, StoreIdentity, TruthStore, VectorEntity,
    VectorProgress, VectorStore, remove_other_vector_stores,
};
use tokio::sync::watch;
use tokio::task::JoinHandle as TokioJoinHandle;
use tracing::{error, info, warn};

use crate::clock::Clock;
use crate::config::{DaemonConfig, EmbedderFactory};
use crate::error::store_error_code;
use crate::writer::WriterHandle;

const MAX_CONFIG_FILE_BYTES: u64 = 256 * 1024;
const BATCH_ENTITY_LIMIT: usize = 32;
/// Between English prose (about 4) and Chinese (about 1).
const CHARS_PER_TOKEN_ESTIMATE: usize = 2;
const MIN_BATCH_CHARS: usize = 256;
const RELOAD_WAIT_CAP: Duration = Duration::from_secs(2);

/// Reason code for a pause after which the embedder must be built again.
const EMBEDDER_PANICKED: &str = "embedder_panicked";

type VectorCache = HashMap<[u8; 32], Vec<f32>>;

#[derive(Clone)]
struct VectorWorkerConfig {
    paths: SiltbedPaths,
    identity: StoreIdentity,
    clock: Clock,
    embedder_factory: EmbedderFactory,
    min_pending: usize,
    max_wait: Duration,
    idle_unload: Duration,
    retry_initial: Duration,
    retry_max: Duration,
    batch_token_budget: usize,
    batch_deadline: Duration,
}

impl VectorWorkerConfig {
    fn from_daemon(config: &DaemonConfig, identity: StoreIdentity) -> Self {
        let retry_initial = config.vector_retry_initial;
        let retry_max = config.vector_retry_max.max(retry_initial);
        Self {
            paths: config.paths.clone(),
            identity,
            clock: Arc::clone(&config.clock),
            embedder_factory: Arc::clone(&config.embedder_factory),
            min_pending: config.vector_min_pending.max(1),
            max_wait: config.vector_max_wait,
            idle_unload: config.vector_idle_unload,
            retry_initial,
            retry_max,
            batch_token_budget: config.vector_batch_token_budget.max(1),
            batch_deadline: config.vector_batch_deadline,
        }
    }

    fn now_ms(&self) -> i64 {
        (self.clock)()
    }

    fn max_batch_chars(&self) -> usize {
        self.batch_token_budget
            .saturating_mul(CHARS_PER_TOKEN_ESTIMATE)
            .max(MIN_BATCH_CHARS)
    }
}

#[derive(Default)]
struct WakeState {
    dirty: bool,
    reload_seq: u64,
    cleanup_happened: bool,
    closing: bool,
}

struct Shared {
    cfg: VectorWorkerConfig,
    writer: WriterHandle,
    vectors: Mutex<Option<VectorStore>>,
    wake_state: Mutex<WakeState>,
    wake_cv: Condvar,
    status_tx: watch::Sender<EmbeddingStatus>,
    reload_applied_tx: watch::Sender<u64>,
}

impl Shared {
    fn publish_status(&self, next: EmbeddingStatus) {
        let _ = self.status_tx.send_if_modified(|cur| {
            let changed = *cur != next;
            *cur = next;
            changed
        });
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

    fn is_closing(&self) -> bool {
        self.wake_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .closing
    }

    fn is_closing_or_reloading(&self, applied_reload: u64) -> bool {
        let wake = self
            .wake_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        wake.closing || wake.reload_seq != applied_reload
    }
}

/// Cloneable handle used by HTTP handlers and `finish_purge` to inspect status, trigger config
/// reloads, or borrow the vector database slot under `vectors_lock`.
#[derive(Clone)]
pub(crate) struct VectorHandle {
    shared: Arc<Shared>,
}

/// Owns the vector background OS thread and its `writer.changes()` bridge task.
pub(crate) struct VectorThread {
    shared: Arc<Shared>,
    watcher_task: TokioJoinHandle<()>,
    thread: JoinHandle<()>,
}

/// Spawn the background embedding thread and subscribe it to `writer.changes()`.
///
/// Returns immediately; when no embedding is configured, neither `vectors/` nor `models/` is
/// created and the embedder factory is never called.
pub(crate) fn spawn(
    config: &DaemonConfig,
    identity: StoreIdentity,
    writer: &WriterHandle,
) -> Result<(VectorHandle, VectorThread), io::Error> {
    let worker_cfg = VectorWorkerConfig::from_daemon(config, identity);
    let initial_status = match read_embedding_config(&worker_cfg.paths) {
        EmbeddingChoice::Off => EmbeddingStatus::off(),
        EmbeddingChoice::Invalid { reason } => EmbeddingStatus::config_invalid(reason),
        EmbeddingChoice::Builtin(model) => EmbeddingStatus {
            state: EmbeddingState::Waiting,
            model: Some(model.name.to_owned()),
            dimensions: Some(model.dimensions),
            vectors_stored: 0,
            entities_stored: 0,
            pending_memories: 0,
            pending_events: 0,
            skipped_entities: 0,
            file_bytes: 0,
        },
    };
    let (status_tx, _) = watch::channel(initial_status);
    let (reload_applied_tx, _) = watch::channel(0u64);

    let shared = Arc::new(Shared {
        cfg: worker_cfg,
        writer: writer.clone(),
        vectors: Mutex::new(None),
        wake_state: Mutex::new(WakeState {
            dirty: true,
            reload_seq: 0,
            cleanup_happened: false,
            closing: false,
        }),
        wake_cv: Condvar::new(),
        status_tx,
        reload_applied_tx,
    });

    let thread_shared = Arc::clone(&shared);
    let thread = thread::Builder::new()
        .name("vectors".into())
        .spawn(move || {
            if catch_unwind(AssertUnwindSafe(|| run_worker(&thread_shared))).is_err() {
                error!(
                    code = "vector_thread_panicked",
                    "the vector worker thread panicked"
                );
                thread_shared.status_tx.send_modify(|status| {
                    status.state = EmbeddingState::Paused {
                        reason: "vector_thread_panicked".to_owned(),
                        retry_at_ms: None,
                    };
                });
            }
        })?;

    let mut changes_rx = writer.changes();
    let watch_shared = Arc::clone(&shared);
    let watcher_task = tokio::spawn(async move {
        while changes_rx.changed().await.is_ok() {
            watch_shared.wake(|wake| wake.dirty = true);
        }
    });

    let handle = VectorHandle {
        shared: Arc::clone(&shared),
    };
    let owner = VectorThread {
        shared,
        watcher_task,
        thread,
    };
    Ok((handle, owner))
}

impl VectorHandle {
    /// Non-blocking snapshot of the latest published embedding status.
    pub(crate) fn status(&self) -> EmbeddingStatus {
        self.shared.status_tx.borrow().clone()
    }

    /// Ask the worker to re-read `config.toml`, clear pause/skip counters, and apply any change.
    ///
    /// Waits briefly for the worker to observe the reload so callers immediately see the updated
    /// state when idle or paused, without blocking indefinitely if a slow batch is in flight.
    pub(crate) async fn reload(&self) -> EmbeddingStatus {
        let mut applied_rx = self.shared.reload_applied_tx.subscribe();
        let target_seq = {
            let mut wake = self
                .shared
                .wake_state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            wake.reload_seq = wake.reload_seq.saturating_add(1);
            wake.dirty = true;
            let seq = wake.reload_seq;
            self.shared.wake_cv.notify_one();
            seq
        };

        let _ = tokio::time::timeout(RELOAD_WAIT_CAP, async {
            let _ = applied_rx.wait_for(|&applied| applied >= target_seq).await;
        })
        .await;

        self.status()
    }

    /// Borrow the vector store slot under `vectors_lock` for `finish_purge` (§4.5).
    ///
    /// Must only be called inside `index.borrow_for_cleanup` from a writer job holding
    /// `maintenance_lock`, preserving `maintenance_lock -> writer job -> index_lock -> vectors_lock`.
    pub(crate) fn borrow_for_cleanup<T, F>(&self, f: F) -> T
    where
        F: FnOnce(&mut Option<VectorStore>) -> T,
    {
        let (result, refreshed_progress) = {
            let mut slot = self
                .shared
                .vectors
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let res = f(&mut slot);
            let progress = slot.as_ref().and_then(|store| store.progress().ok());
            (res, progress)
        };

        if let Some(progress) = refreshed_progress {
            // In place: the worker may be publishing a new state at the same time.
            self.shared
                .status_tx
                .send_modify(|status| apply_progress(status, progress));
        }

        // Release `vectors_lock` before taking `wake_state` to obey lock ordering.
        self.shared.wake(|wake| {
            wake.cleanup_happened = true;
            wake.dirty = true;
        });
        result
    }
}

impl VectorThread {
    pub(crate) fn shut_down(self) {
        self.watcher_task.abort();
        self.shared.wake(|wake| wake.closing = true);
        if self.thread.join().is_err() {
            error!(
                code = "vector_thread_panicked",
                "the vector worker thread panicked"
            );
        }
    }
}

struct ActiveModel {
    builtin: &'static BuiltinModel,
    spec: EmbedSpec,
    spec_id: String,
    embedder: Option<Arc<dyn Embedder>>,
    model_loaded: bool,
    other_stores_pruned: bool,
}

struct WorkerState {
    choice: EmbeddingChoice,
    active: Option<ActiveModel>,
    truth_ro: Option<TruthStore>,
    last_progress: VectorProgress,
    active_run: bool,
    idle_since: Option<Instant>,
    pause_until: Option<Instant>,
    pause_failures: u32,
    reopened_once: bool,
    applied_reload_seq: u64,
}

impl WorkerState {
    fn new() -> Self {
        Self {
            choice: EmbeddingChoice::Off,
            active: None,
            truth_ro: None,
            last_progress: VectorProgress::default(),
            active_run: false,
            idle_since: None,
            pause_until: None,
            pause_failures: 0,
            reopened_once: false,
            applied_reload_seq: 0,
        }
    }

    fn status(&self, state: EmbeddingState) -> EmbeddingStatus {
        match &self.active {
            Some(active) => EmbeddingStatus {
                state,
                model: Some(active.builtin.name.to_owned()),
                dimensions: Some(active.spec.dimensions),
                vectors_stored: self.last_progress.vectors_stored,
                entities_stored: self.last_progress.entities_stored,
                pending_memories: self.last_progress.pending_memories,
                pending_events: self.last_progress.pending_events,
                skipped_entities: self.last_progress.skipped_entities,
                file_bytes: self.last_progress.file_bytes,
            },
            None => match self.choice {
                EmbeddingChoice::Off => EmbeddingStatus::off(),
                EmbeddingChoice::Invalid { reason } => EmbeddingStatus::config_invalid(reason),
                EmbeddingChoice::Builtin(model) => EmbeddingStatus {
                    state,
                    model: Some(model.name.to_owned()),
                    dimensions: Some(model.dimensions),
                    vectors_stored: self.last_progress.vectors_stored,
                    entities_stored: self.last_progress.entities_stored,
                    pending_memories: self.last_progress.pending_memories,
                    pending_events: self.last_progress.pending_events,
                    skipped_entities: self.last_progress.skipped_entities,
                    file_bytes: self.last_progress.file_bytes,
                },
            },
        }
    }

    fn publish(&self, shared: &Shared, state: EmbeddingState) {
        shared.publish_status(self.status(state));
    }

    fn enter_pause(&mut self, shared: &Shared, reason: &'static str) {
        self.active_run = false;
        if self.idle_since.is_none() {
            self.idle_since = Some(Instant::now());
        }
        self.pause_failures = self.pause_failures.saturating_add(1);
        let delay = retry_delay(
            self.pause_failures,
            shared.cfg.retry_initial,
            shared.cfg.retry_max,
        );
        let delay_ms = i64::try_from(delay.as_millis()).unwrap_or(i64::MAX);
        let retry_at_ms = shared.cfg.now_ms().saturating_add(delay_ms);
        let retry_at = Instant::now() + delay;
        self.pause_until = Some(retry_at);
        warn!(
            code = reason,
            failures = self.pause_failures,
            retry_delay_ms = delay_ms,
            "background embedding paused"
        );
        self.publish(
            shared,
            EmbeddingState::Paused {
                reason: reason.to_owned(),
                retry_at_ms: Some(retry_at_ms),
            },
        );
    }

    fn clear_pause(&mut self) {
        self.pause_until = None;
        self.pause_failures = 0;
        self.reopened_once = false;
    }

    fn unload_model_if_loaded(&mut self) {
        let Some(active) = self.active.as_mut() else {
            return;
        };
        if !active.model_loaded {
            return;
        }
        if let Some(embedder) = active.embedder.as_ref() {
            let emb = Arc::clone(embedder);
            let res = catch_unwind(AssertUnwindSafe(move || emb.unload()));
            if res.is_err() {
                warn!(
                    code = "embedder_panicked",
                    "embedder panicked during unload; dropping instance"
                );
                active.embedder = None;
            }
        }
        active.model_loaded = false;
        self.idle_since = None;
    }
}

fn run_worker(shared: &Shared) {
    let mut state = WorkerState::new();
    apply_config(shared, &mut state, false);

    loop {
        if shared.is_closing() {
            break;
        }

        if let Some(pending_reload) = take_pending_reload(shared, state.applied_reload_seq) {
            apply_config(shared, &mut state, true);
            state.applied_reload_seq = pending_reload;
            let _ = shared.reload_applied_tx.send(pending_reload);
            continue;
        }

        if let Some(reason) = shared.writer.halted_reason() {
            state.unload_model_if_loaded();
            state.publish(
                shared,
                EmbeddingState::Paused {
                    reason: reason.to_owned(),
                    retry_at_ms: None,
                },
            );
            if wait_for_event(shared, &mut state, None) {
                break;
            }
            continue;
        }

        if state.active.is_none() {
            if wait_for_event(shared, &mut state, None) {
                break;
            }
            continue;
        }

        if let Some(retry_at) = state.pause_until {
            let now = Instant::now();
            if now < retry_at {
                let deadline = compute_next_deadline(shared, &state, Some(retry_at));
                if wait_for_event(shared, &mut state, deadline) {
                    break;
                }
                maybe_unload_idle(shared, &mut state);
                continue;
            }
            // Retry timer expired: leave `pause_failures` intact so repeated failures back off.
            state.pause_until = None;
            state.reopened_once = false;
        }

        if !ensure_truth_ro(shared, &mut state) {
            continue;
        }

        if !ensure_store_and_catch_up(shared, &mut state) {
            continue;
        }

        let pending_total = state
            .last_progress
            .pending_memories
            .saturating_add(state.last_progress.pending_events);

        if pending_total == 0 {
            state.active_run = false;
            state.pause_failures = 0;
            state.reopened_once = false;
            prune_other_stores_if_needed(shared, &mut state);
            if state.idle_since.is_none() && state.active.as_ref().is_some_and(|a| a.model_loaded) {
                state.idle_since = Some(Instant::now());
            }
            maybe_unload_idle(shared, &mut state);
            state.publish(shared, EmbeddingState::Idle);
            let deadline = compute_next_deadline(shared, &state, None);
            if wait_for_event(shared, &mut state, deadline) {
                break;
            }
            maybe_unload_idle(shared, &mut state);
            continue;
        }

        let now_ms = shared.cfg.now_ms();
        if !should_start_computing(shared, &state, pending_total, now_ms) {
            if state.idle_since.is_none() && state.active.as_ref().is_some_and(|a| a.model_loaded) {
                state.idle_since = Some(Instant::now());
            }
            maybe_unload_idle(shared, &mut state);
            state.publish(shared, EmbeddingState::Waiting);
            let wait_deadline = wait_start_deadline(shared, &state, now_ms);
            let deadline = compute_next_deadline(shared, &state, wait_deadline);
            if wait_for_event(shared, &mut state, deadline) {
                break;
            }
            maybe_unload_idle(shared, &mut state);
            continue;
        }

        state.active_run = true;
        state.idle_since = None;
        state.publish(shared, EmbeddingState::Computing);

        let rest = run_one_batch(shared, &mut state);
        if let Some(rest_dur) = rest
            && !rest_dur.is_zero()
            && rest_between_batches(shared, state.applied_reload_seq, rest_dur)
        {
            break;
        }
    }

    // Clean shutdown: release model weights and close vector DB handle under `vectors_lock`.
    state.unload_model_if_loaded();
    close_vector_slot(shared);
}

fn take_pending_reload(shared: &Shared, applied_seq: u64) -> Option<u64> {
    let wake = shared
        .wake_state
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    (wake.reload_seq != applied_seq).then_some(wake.reload_seq)
}

fn wait_for_event(shared: &Shared, state: &mut WorkerState, deadline: Option<Instant>) -> bool {
    let mut wake = shared
        .wake_state
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    loop {
        if wake.closing {
            return true;
        }
        if wake.reload_seq != state.applied_reload_seq {
            return false;
        }
        if (wake.dirty || wake.cleanup_happened)
            && state.active.is_some()
            && state.pause_until.is_none()
            && shared.writer.halted_reason().is_none()
        {
            wake.dirty = false;
            wake.cleanup_happened = false;
            return false;
        }
        // Clear stale dirty flags when inactive/paused so we don't spin.
        if state.active.is_none() || state.pause_until.is_some() {
            wake.dirty = false;
            wake.cleanup_happened = false;
        }
        match deadline {
            None => {
                wake = shared
                    .wake_cv
                    .wait(wake)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            Some(until) => {
                let Some(rem) = until.checked_duration_since(Instant::now()) else {
                    return false;
                };
                let (next_wake, _) = shared
                    .wake_cv
                    .wait_timeout(wake, rem)
                    .unwrap_or_else(PoisonError::into_inner);
                wake = next_wake;
            }
        }
    }
}

/// Rest between batches while remaining immediately interruptible by shutdown or reload.
fn rest_between_batches(shared: &Shared, applied_reload: u64, duration: Duration) -> bool {
    let until = Instant::now() + duration;
    let mut wake = shared
        .wake_state
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    loop {
        if wake.closing {
            return true;
        }
        if wake.reload_seq != applied_reload {
            return false;
        }
        let Some(rem) = until.checked_duration_since(Instant::now()) else {
            return false;
        };
        let (next_wake, _) = shared
            .wake_cv
            .wait_timeout(wake, rem)
            .unwrap_or_else(PoisonError::into_inner);
        wake = next_wake;
    }
}

fn compute_next_deadline(
    shared: &Shared,
    state: &WorkerState,
    primary: Option<Instant>,
) -> Option<Instant> {
    let unload_at = state
        .idle_since
        .filter(|_| state.active.as_ref().is_some_and(|a| a.model_loaded))
        .map(|since| since + shared.cfg.idle_unload);
    match (primary, unload_at) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn maybe_unload_idle(shared: &Shared, state: &mut WorkerState) {
    if let Some(since) = state.idle_since
        && since.elapsed() >= shared.cfg.idle_unload
    {
        state.unload_model_if_loaded();
    }
}

fn should_start_computing(
    shared: &Shared,
    state: &WorkerState,
    pending_total: usize,
    now_ms: i64,
) -> bool {
    if state.active_run
        || state.last_progress.pending_memories > 0
        || pending_total >= shared.cfg.min_pending
    {
        return true;
    }
    let Some(oldest) = state.last_progress.oldest_enqueued_at else {
        return false;
    };
    let max_wait_ms = i64::try_from(shared.cfg.max_wait.as_millis()).unwrap_or(i64::MAX);
    now_ms.saturating_sub(oldest) >= max_wait_ms
}

fn wait_start_deadline(shared: &Shared, state: &WorkerState, now_ms: i64) -> Option<Instant> {
    let oldest = state.last_progress.oldest_enqueued_at?;
    let max_wait_ms = i64::try_from(shared.cfg.max_wait.as_millis()).unwrap_or(i64::MAX);
    let elapsed_ms = now_ms.saturating_sub(oldest);
    let rem_ms = max_wait_ms.saturating_sub(elapsed_ms).max(0);
    let rem = Duration::from_millis(u64::try_from(rem_ms).unwrap_or(0));
    Some(Instant::now() + rem)
}

fn close_vector_slot(shared: &Shared) {
    let mut slot = shared
        .vectors
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    *slot = None;
}

fn build_embedder(
    shared: &Shared,
    model: &'static BuiltinModel,
) -> Result<Arc<dyn Embedder>, &'static str> {
    let factory = Arc::clone(&shared.cfg.embedder_factory);
    let models_dir = shared.cfg.paths.models_dir();
    catch_unwind(AssertUnwindSafe(move || factory(&models_dir, model))).map_err(|_| {
        error!(
            code = "embedder_panicked",
            "embedder factory panicked while creating embedder"
        );
        "embedder_panicked"
    })
}

#[allow(clippy::too_many_lines)]
fn apply_config(shared: &Shared, state: &mut WorkerState, is_reload: bool) {
    let choice = read_embedding_config(&shared.cfg.paths);
    state.choice = choice;
    state.clear_pause();
    state.active_run = false;
    state.idle_since = None;

    match choice {
        EmbeddingChoice::Off => {
            close_vector_slot(shared);
            state.unload_model_if_loaded();
            state.active = None;
            state.last_progress = VectorProgress::default();
            state.publish(shared, EmbeddingState::Off);
        }
        EmbeddingChoice::Invalid { reason } => {
            close_vector_slot(shared);
            state.unload_model_if_loaded();
            state.active = None;
            state.last_progress = VectorProgress::default();
            warn!(code = reason, "embedding config is invalid; staying off");
            state.publish(
                shared,
                EmbeddingState::ConfigInvalid {
                    reason: reason.to_owned(),
                },
            );
        }
        EmbeddingChoice::Builtin(model) => {
            let same_model = state
                .active
                .as_ref()
                .is_some_and(|cur| cur.builtin.name == model.name);

            if !same_model {
                close_vector_slot(shared);
                state.unload_model_if_loaded();
                state.last_progress = VectorProgress::default();
                let embedder = match build_embedder(shared, model) {
                    Ok(emb) => emb,
                    Err(reason) => {
                        state.active = None;
                        state.enter_pause(shared, reason);
                        return;
                    }
                };
                let spec = embedder.spec().clone();
                let spec_id = spec.id();
                state.active = Some(ActiveModel {
                    builtin: model,
                    spec,
                    spec_id,
                    embedder: Some(embedder),
                    model_loaded: false,
                    other_stores_pruned: false,
                });
            } else if let Some(active) = state.active.as_mut() {
                if active.embedder.is_none() {
                    match build_embedder(shared, model) {
                        Ok(emb) => {
                            let spec = emb.spec().clone();
                            active.spec_id = spec.id();
                            active.spec = spec;
                            active.embedder = Some(emb);
                        }
                        Err(reason) => {
                            state.enter_pause(shared, reason);
                            return;
                        }
                    }
                }
                if is_reload {
                    // Reset skipped-entity counters on reload (§4.5).
                    let reset_err = {
                        let mut slot = shared
                            .vectors
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner);
                        slot.as_mut().map(VectorStore::reset_failures)
                    };
                    if let Some(Err(err)) = reset_err {
                        warn!(
                            code = store_error_code(&err),
                            "failed to reset vector failure counts on reload"
                        );
                    }
                }
            }

            if is_reload {
                // Ensure `reset_failures` also runs if the store was closed before reload.
                let spec_and_dims = state
                    .active
                    .as_ref()
                    .map(|a| (a.spec_id.clone(), a.spec.dimensions));
                if let Some((spec_id, dimensions)) = spec_and_dims {
                    let res = {
                        let mut slot = shared
                            .vectors
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner);
                        if slot.is_none() {
                            match VectorStore::open(
                                &shared.cfg.paths,
                                &shared.cfg.identity,
                                &spec_id,
                                dimensions,
                            ) {
                                Ok(mut store) => {
                                    let _ = store.reset_failures();
                                    let progress = store.progress().ok();
                                    *slot = Some(store);
                                    Ok(progress)
                                }
                                Err(err) => Err(err),
                            }
                        } else {
                            Ok(slot.as_ref().and_then(|s| s.progress().ok()))
                        }
                    };
                    match res {
                        Ok(Some(progress)) => state.last_progress = progress,
                        Ok(None) => {}
                        Err(err) => {
                            warn!(
                                code = store_error_code(&err),
                                "failed to open vector store during reload"
                            );
                        }
                    }
                }
            }

            state.publish(shared, EmbeddingState::Waiting);
        }
    }
}

fn ensure_truth_ro(shared: &Shared, state: &mut WorkerState) -> bool {
    if state.truth_ro.is_some() {
        return true;
    }
    match TruthStore::open_read_only(&shared.cfg.paths.store_db()) {
        Ok(store) => {
            state.truth_ro = Some(store);
            true
        }
        Err(err) => {
            warn!(
                code = store_error_code(&err),
                "vector worker failed to open read-only truth store"
            );
            if let Some(reason) = err.corruption() {
                shared.writer.halt(reason);
                state.enter_pause(shared, "store_corrupt");
            } else {
                state.enter_pause(shared, store_error_code(&err));
            }
            false
        }
    }
}

fn ensure_store_and_catch_up(shared: &Shared, state: &mut WorkerState) -> bool {
    let Some(active) = state.active.as_ref() else {
        return false;
    };
    let spec_id = active.spec_id.clone();
    let dimensions = active.spec.dimensions;
    let Some(truth) = state.truth_ro.as_ref() else {
        return false;
    };

    let now_ms = shared.cfg.now_ms();
    let op_res = {
        let mut slot = shared
            .vectors
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        ensure_open_in_slot(shared, &mut slot, &spec_id, dimensions).and_then(|()| {
            let Some(store) = slot.as_mut() else {
                return Err(StoreError::VectorStore {
                    reason: "slot_empty",
                });
            };
            store.catch_up(truth, now_ms)?;
            store.progress()
        })
    };

    match op_res {
        Ok(progress) => {
            state.last_progress = progress;
            true
        }
        Err(err) => {
            handle_store_error(shared, state, &err, "catch_up");
            false
        }
    }
}

fn ensure_open_in_slot(
    shared: &Shared,
    slot: &mut Option<VectorStore>,
    spec_id: &str,
    dimensions: usize,
) -> Result<(), StoreError> {
    if slot
        .as_ref()
        .is_some_and(|s| s.spec_id() == spec_id && s.dimensions() == dimensions)
    {
        return Ok(());
    }
    *slot = None;
    let opened = VectorStore::open(&shared.cfg.paths, &shared.cfg.identity, spec_id, dimensions)?;
    *slot = Some(opened);
    Ok(())
}

fn prune_other_stores_if_needed(shared: &Shared, state: &mut WorkerState) {
    let Some(active) = state.active.as_mut() else {
        return;
    };
    if active.other_stores_pruned {
        return;
    }
    let keep = active.spec_id.clone();
    let res = {
        let _slot = shared
            .vectors
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        remove_other_vector_stores(&shared.cfg.paths, Some(&keep))
    };
    match res {
        Ok(removed) => {
            if !removed.is_empty() {
                info!(removed = removed.len(), "removed old vector store files");
            }
            active.other_stores_pruned = true;
        }
        Err(err) => {
            warn!(
                code = store_error_code(&err),
                "failed to remove old vector store files"
            );
        }
    }
}

fn handle_store_error(
    shared: &Shared,
    state: &mut WorkerState,
    err: &StoreError,
    context: &'static str,
) {
    warn!(
        code = store_error_code(err),
        context, "vector worker store operation failed"
    );
    if let Some(reason) = err.corruption()
        && let Some(truth) = state.truth_ro.as_ref()
        && !matches!(truth.integrity_check(), Ok(true))
    {
        shared.writer.halt(reason);
        state.enter_pause(shared, "store_corrupt");
        return;
    }
    if !state.reopened_once {
        // Close and let the next iteration reopen the vector store once before pausing (§4.5).
        state.reopened_once = true;
        close_vector_slot(shared);
        return;
    }
    close_vector_slot(shared);
    state.enter_pause(shared, "vector_store_error");
}

struct PreparedPart {
    version_id: String,
    chunk_no: usize,
    part_no: usize,
    text_hash: [u8; 32],
}

struct PreparedEntity {
    entity: VectorEntity,
    texts_hash: [u8; 32],
    parts: Vec<PreparedPart>,
}

enum EmbedCallError {
    EntityFailed,
    GlobalPause(&'static str),
    Panicked,
}

#[allow(clippy::too_many_lines)]
fn run_one_batch(shared: &Shared, state: &mut WorkerState) -> Option<Duration> {
    let active = state.active.as_mut()?;
    let embedder = if let Some(emb) = active.embedder.as_ref() {
        Arc::clone(emb)
    } else {
        match build_embedder(shared, active.builtin) {
            Ok(emb) => {
                active.embedder = Some(Arc::clone(&emb));
                emb
            }
            Err(reason) => {
                state.enter_pause(shared, reason);
                return None;
            }
        }
    };
    let dimensions = active.spec.dimensions;
    let truth = state.truth_ro.as_ref()?;
    let batch_started = Instant::now();

    // 1. Fetch pending texts under `vectors_lock` (handling `resync_required` transparently).
    let entities = match fetch_pending_batch(shared, truth) {
        Ok(Some(list)) => list,
        Ok(None) => return None,
        Err(err) => {
            handle_store_error(shared, state, &err, "pending_texts");
            return None;
        }
    };
    if entities.is_empty() {
        return None;
    }

    // 2. Trim, split, and hash each part outside `vectors_lock`.
    let mut prepared: Vec<PreparedEntity> = Vec::with_capacity(entities.len());
    let mut failed_entities: BTreeSet<VectorEntity> = BTreeSet::new();
    let mut unique_texts: HashMap<[u8; 32], String> = HashMap::new();
    let mut unique_order: Vec<[u8; 32]> = Vec::new();

    for item in entities {
        if item.chunks.is_empty() {
            prepared.push(PreparedEntity {
                entity: item.entity,
                texts_hash: item.texts_hash,
                parts: Vec::new(),
            });
            continue;
        }

        let mut entity_parts = Vec::new();
        let mut entity_failed = false;

        for chunk in &item.chunks {
            let trimmed = chunk.text.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(a) = state.active.as_mut() {
                a.model_loaded = true;
            }
            let split_res = split_checked(&embedder, trimmed);
            let parts = match split_res {
                Ok(parts) => parts,
                Err(EmbedCallError::EntityFailed) => {
                    entity_failed = true;
                    break;
                }
                Err(EmbedCallError::GlobalPause(reason)) => {
                    state.enter_pause(shared, reason);
                    return None;
                }
                Err(EmbedCallError::Panicked) => {
                    if let Some(a) = state.active.as_mut() {
                        a.embedder = None;
                        a.model_loaded = false;
                    }
                    state.enter_pause(shared, "embedder_panicked");
                    return None;
                }
            };

            for (part_no, raw_part) in parts.into_iter().enumerate() {
                let text = raw_part.trim();
                if text.is_empty() {
                    continue;
                }
                let text_hash = sha256(text.as_bytes());
                if let Entry::Vacant(entry) = unique_texts.entry(text_hash) {
                    entry.insert(text.to_owned());
                    unique_order.push(text_hash);
                }
                entity_parts.push(PreparedPart {
                    version_id: chunk.version_id.clone(),
                    chunk_no: chunk.chunk_no,
                    part_no,
                    text_hash,
                });
            }
        }

        if entity_failed {
            failed_entities.insert(item.entity);
        } else {
            prepared.push(PreparedEntity {
                entity: item.entity,
                texts_hash: item.texts_hash,
                parts: entity_parts,
            });
        }
    }

    // 3. Look up reusable vectors in the current vector store under `vectors_lock`.
    let mut cached_vectors: HashMap<[u8; 32], Vec<f32>> = HashMap::new();
    if !unique_order.is_empty() {
        let lookup_res = lookup_existing_vectors(shared, &unique_order);
        match lookup_res {
            Ok(Some(found)) => cached_vectors = found,
            Ok(None) => return None,
            Err(err) => {
                handle_store_error(shared, state, &err, "vector_of_text");
                return None;
            }
        }
    }

    // 4. Compute remaining unique texts outside `vectors_lock`.
    let to_compute: Vec<([u8; 32], String)> = unique_order
        .into_iter()
        .filter(|h| !cached_vectors.contains_key(h))
        .filter_map(|h| unique_texts.remove(&h).map(|t| (h, t)))
        .collect();

    let mut failed_hashes: BTreeSet<[u8; 32]> = BTreeSet::new();
    let mut last_group_elapsed = Duration::ZERO;
    let mut remaining = to_compute.as_slice();

    // One event can be far longer than a batch, so each group has its own deadline and rest.
    while !remaining.is_empty() {
        if rest_between_batches(shared, state.applied_reload_seq, last_group_elapsed / 2)
            || shared.is_closing_or_reloading(state.applied_reload_seq)
        {
            return None;
        }
        let (group, rest) = remaining.split_at(group_len(remaining, shared.cfg.max_batch_chars()));
        remaining = rest;
        if let Some(a) = state.active.as_mut() {
            a.model_loaded = true;
        }
        let started = Instant::now();
        let computed = embed_group(
            shared,
            state.applied_reload_seq,
            &embedder,
            group,
            dimensions,
        );
        last_group_elapsed = started.elapsed();
        match computed {
            Ok(Some(results)) => {
                for ((hash, _), vector) in group.iter().zip(results) {
                    match vector {
                        Some(vector) => {
                            cached_vectors.insert(*hash, vector);
                        }
                        None => {
                            failed_hashes.insert(*hash);
                        }
                    }
                }
            }
            Ok(None) => return None,
            Err(reason) => {
                if reason == EMBEDDER_PANICKED
                    && let Some(a) = state.active.as_mut()
                {
                    a.embedder = None;
                    a.model_loaded = false;
                }
                state.enter_pause(shared, reason);
                return None;
            }
        }
    }

    // 5. Assemble ready entities and failed entities.
    let mut ready_entities: Vec<EntityVectors> = Vec::with_capacity(prepared.len());
    for item in prepared {
        let mut parts_out = Vec::with_capacity(item.parts.len());
        let mut bad = false;
        for part in item.parts {
            if failed_hashes.contains(&part.text_hash) {
                bad = true;
                break;
            }
            let Some(vec) = cached_vectors.get(&part.text_hash) else {
                bad = true;
                break;
            };
            parts_out.push(PartVector {
                version_id: part.version_id,
                chunk_no: part.chunk_no,
                part_no: part.part_no,
                text_hash: part.text_hash,
                vector: vec.clone(),
            });
        }
        if bad {
            failed_entities.insert(item.entity);
        } else {
            ready_entities.push(EntityVectors {
                entity: item.entity,
                texts_hash: item.texts_hash,
                parts: parts_out,
            });
        }
    }

    // 6. Commit vectors and record per-entity failures under `vectors_lock`.
    let failed_list: Vec<VectorEntity> = failed_entities.into_iter().collect();
    let commit_res = commit_batch(shared, truth, ready_entities, &failed_list);
    match commit_res {
        Ok(Some((committed, stale_count, progress))) => {
            state.last_progress = progress;
            state.pause_failures = 0;
            state.reopened_once = false;
            info!(
                committed,
                stale = stale_count,
                failed = failed_list.len(),
                elapsed_ms = u64::try_from(batch_started.elapsed().as_millis()).unwrap_or(u64::MAX),
                "embedding batch completed"
            );
            state.publish(shared, EmbeddingState::Computing);
            Some(last_group_elapsed / 2)
        }
        Ok(None) => None,
        Err(err) => {
            handle_store_error(shared, state, &err, "commit");
            None
        }
    }
}

/// How many of `texts` to embed in one call: at least one, then as many as fit in `max_chars`.
fn group_len(texts: &[([u8; 32], String)], max_chars: usize) -> usize {
    let mut chars = 0usize;
    let fitting = texts
        .iter()
        .take_while(|(_, text)| {
            chars = chars.saturating_add(text.chars().count());
            chars <= max_chars
        })
        .count();
    fitting.max(1)
}

/// Embed one group, giving `None` for each text that cannot be embedded. `Ok(None)` means that a
/// shutdown or reload came first, and `Err` is the reason to pause everything.
fn embed_group(
    shared: &Shared,
    applied_reload: u64,
    embedder: &Arc<dyn Embedder>,
    group: &[([u8; 32], String)],
    dimensions: usize,
) -> Result<Option<Vec<Option<Vec<f32>>>>, &'static str> {
    let embed = |texts: &[&str]| {
        let deadline = Instant::now() + shared.cfg.batch_deadline;
        match embed_checked(embedder, texts, dimensions, deadline) {
            Ok(vectors) => Ok(Some(vectors)),
            Err(EmbedCallError::EntityFailed) => Ok(None),
            Err(EmbedCallError::GlobalPause(reason)) => Err(reason),
            Err(EmbedCallError::Panicked) => Err(EMBEDDER_PANICKED),
        }
    };

    let texts: Vec<&str> = group.iter().map(|(_, text)| text.as_str()).collect();
    if let Some(vectors) = embed(&texts)? {
        return Ok(Some(vectors.into_iter().map(Some).collect()));
    }
    if texts.len() == 1 {
        return Ok(Some(vec![None]));
    }
    // One by one, so that a single bad text does not fail the others.
    let mut results = Vec::with_capacity(texts.len());
    for text in texts {
        if shared.is_closing_or_reloading(applied_reload) {
            return Ok(None);
        }
        results.push(embed(&[text])?.and_then(|mut vectors| vectors.pop()));
    }
    Ok(Some(results))
}

fn fetch_pending_batch(
    shared: &Shared,
    truth: &TruthStore,
) -> Result<Option<Vec<EntityTexts>>, StoreError> {
    let max_chars = shared.cfg.max_batch_chars();
    let mut slot = shared
        .vectors
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let Some(store) = slot.as_mut() else {
        return Ok(None);
    };
    for attempt in 0..2 {
        match store.pending_texts(truth, BATCH_ENTITY_LIMIT, max_chars) {
            Ok(items) => return Ok(Some(items)),
            Err(err) if is_resync_required(&err) && attempt == 0 => {
                store.catch_up(truth, shared.cfg.now_ms())?;
            }
            Err(err) => return Err(err),
        }
    }
    Ok(Some(Vec::new()))
}

fn lookup_existing_vectors(
    shared: &Shared,
    hashes: &[[u8; 32]],
) -> Result<Option<VectorCache>, StoreError> {
    let slot = shared
        .vectors
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let Some(store) = slot.as_ref() else {
        return Ok(None);
    };
    let mut found = HashMap::new();
    for hash in hashes {
        if let Some(vec) = store.vector_of_text(hash)? {
            found.insert(*hash, vec);
        }
    }
    Ok(Some(found))
}

fn commit_batch(
    shared: &Shared,
    truth: &TruthStore,
    ready: Vec<EntityVectors>,
    failed: &[VectorEntity],
) -> Result<Option<(usize, usize, VectorProgress)>, StoreError> {
    let mut slot = shared
        .vectors
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let Some(store) = slot.as_mut() else {
        // Store was removed during `finish_purge` while this batch was in flight; discard safely.
        return Ok(None);
    };

    let report = if ready.is_empty() {
        siltbed_store::CommitReport::default()
    } else {
        match store.commit(truth, ready.clone()) {
            Ok(rep) => rep,
            Err(err) if is_resync_required(&err) => {
                store.catch_up(truth, shared.cfg.now_ms())?;
                store.commit(truth, ready)?
            }
            Err(err) => return Err(err),
        }
    };

    if !failed.is_empty() {
        store.mark_failed(failed)?;
    }
    let progress = store.progress()?;
    Ok(Some((report.committed, report.stale, progress)))
}

fn split_checked(embedder: &Arc<dyn Embedder>, text: &str) -> Result<Vec<String>, EmbedCallError> {
    let emb = Arc::clone(embedder);
    let res = catch_unwind(AssertUnwindSafe(move || {
        emb.split(text)
            .map(|parts| parts.into_iter().map(str::to_owned).collect::<Vec<_>>())
    }));
    match res {
        Ok(Ok(parts)) => Ok(parts),
        Ok(Err(EmbedError::InputTooLong)) => Err(EmbedCallError::EntityFailed),
        Ok(Err(err)) => Err(EmbedCallError::GlobalPause(err.code())),
        Err(_) => Err(EmbedCallError::Panicked),
    }
}

fn embed_checked(
    embedder: &Arc<dyn Embedder>,
    texts: &[&str],
    dimensions: usize,
    deadline: Instant,
) -> Result<Vec<Vec<f32>>, EmbedCallError> {
    let emb = Arc::clone(embedder);
    let res = catch_unwind(AssertUnwindSafe(move || {
        emb.embed(EmbedKind::Document, texts, deadline)
    }));
    match res {
        Ok(Ok(vectors)) => check_and_normalize(vectors, texts.len(), dimensions)
            .map_err(|_| EmbedCallError::EntityFailed),
        Ok(Err(EmbedError::InputTooLong)) => Err(EmbedCallError::EntityFailed),
        Ok(Err(err)) => Err(EmbedCallError::GlobalPause(err.code())),
        Err(_) => Err(EmbedCallError::Panicked),
    }
}

fn is_resync_required(err: &StoreError) -> bool {
    matches!(
        err,
        StoreError::VectorStore {
            reason: "resync_required"
        }
    )
}

fn retry_delay(failures: u32, initial: Duration, max: Duration) -> Duration {
    let shift = failures.saturating_sub(1).min(30);
    let factor = 1_u32.checked_shl(shift).unwrap_or(u32::MAX);
    initial.saturating_mul(factor).min(max)
}

fn apply_progress(status: &mut EmbeddingStatus, progress: VectorProgress) {
    status.vectors_stored = progress.vectors_stored;
    status.entities_stored = progress.entities_stored;
    status.pending_memories = progress.pending_memories;
    status.pending_events = progress.pending_events;
    status.skipped_entities = progress.skipped_entities;
    status.file_bytes = progress.file_bytes;
}

/// Read `<root>/config.toml` without creating any files or following symlinks.
pub(crate) fn read_embedding_config(paths: &SiltbedPaths) -> EmbeddingChoice {
    let path = paths.config_file();
    let meta = match fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return EmbeddingChoice::Off,
        Err(_) => {
            return EmbeddingChoice::Invalid {
                reason: "config_unreadable",
            };
        }
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return EmbeddingChoice::Invalid {
            reason: "unsafe_config_path",
        };
    }
    if meta.len() > MAX_CONFIG_FILE_BYTES {
        return EmbeddingChoice::Invalid {
            reason: "config_too_large",
        };
    }
    let bytes = match fs::read(&path) {
        Ok(b) => b,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return EmbeddingChoice::Off,
        Err(_) => {
            return EmbeddingChoice::Invalid {
                reason: "config_unreadable",
            };
        }
    };
    let Ok(text) = String::from_utf8(bytes) else {
        return EmbeddingChoice::Invalid {
            reason: "invalid_utf8",
        };
    };
    config::parse(&text)
}
