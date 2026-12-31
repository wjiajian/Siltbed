//! Dedicated background thread computing optional local embeddings (`docs/MODULES_AND_ACCESS.md` §4.5).
//!
//! Lock ordering invariant: `maintenance_lock -> writer job -> index_lock -> vectors_lock`.
//! While holding `vectors_lock`, this thread NEVER acquires any other lock, NEVER enqueues writer
//! jobs, and NEVER runs `split`, `embed`, or `unload`.

use std::collections::hash_map::Entry;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use siltbed_core::api::human::{
    EmbeddingQueryState, EmbeddingRemoteStatus, EmbeddingState, EmbeddingStatus,
};
use siltbed_core::embedding::{EmbedKind, EmbedSpec, check_and_normalize};
use siltbed_core::hash::sha256;
use siltbed_core::paths::SiltbedPaths;
use siltbed_embed::catalog::BuiltinModel;
use siltbed_embed::config::{self, EmbeddingChoice, OpenAiCompatibleConfig};
use siltbed_embed::{EmbedError, Embedder, HttpEmbedError, HttpEmbedder};
use siltbed_store::{
    DocumentGroupItem, EgressDecision, EgressGrant, EgressGroupAbort, EntityTexts, EntityVectors,
    PartVector, QueryProjectCheck, StoreError, StoreIdentity, TruthStore, VectorEntity, VectorHit,
    VectorProgress, VectorStore, WithholdReason, authorize_document_group, authorize_query_batch,
    check_entity_egress_in_truth, is_egress_text_secret_free, remove_other_vector_stores,
};
use tokio::sync::{Semaphore, watch};
use tokio::task::JoinHandle as TokioJoinHandle;
use tracing::{debug, error, info, warn};

use crate::clock::Clock;
use crate::config::{DaemonConfig, EmbedderFactory};
use crate::error::store_error_code;
use crate::readers::ReaderPool;
use crate::writer::WriterHandle;

const MAX_CONFIG_FILE_BYTES: u64 = 256 * 1024;
const BATCH_ENTITY_LIMIT: usize = 32;
/// Maximum segments and approximate characters per remote HTTP embedding request (§4.7).
const REMOTE_MAX_SEGMENTS_PER_REQUEST: usize = 32;
const REMOTE_MAX_CHARS_PER_REQUEST: usize = 8_000;
const MAX_RETRY_AFTER_CAP: Duration = Duration::from_hours(1);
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
    query_idle_unload: Duration,
    query_timeout: Duration,
    query_retry_initial: Duration,
    query_retry_max: Duration,
    retry_initial: Duration,
    retry_max: Duration,
    batch_token_budget: usize,
    batch_deadline: Duration,
    remote_rest: Duration,
}

impl VectorWorkerConfig {
    fn from_daemon(config: &DaemonConfig, identity: StoreIdentity) -> Self {
        let retry_initial = config.vector_retry_initial;
        let retry_max = config.vector_retry_max.max(retry_initial);
        let query_retry_initial = config.vector_query_retry_initial;
        let query_retry_max = config.vector_query_retry_max.max(query_retry_initial);
        Self {
            paths: config.paths.clone(),
            identity,
            clock: Arc::clone(&config.clock),
            embedder_factory: Arc::clone(&config.embedder_factory),
            min_pending: config.vector_min_pending.max(1),
            max_wait: config.vector_max_wait,
            idle_unload: config.vector_idle_unload,
            query_idle_unload: config.vector_query_idle_unload,
            query_timeout: config.vector_query_timeout,
            query_retry_initial,
            query_retry_max,
            retry_initial,
            retry_max,
            batch_token_budget: config.vector_batch_token_budget.max(1),
            batch_deadline: config.vector_batch_deadline,
            remote_rest: config.vector_remote_rest,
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

/// Per-instance lifecycle tracking so closing, disabling, or switching models never blocks on a
/// slow/timed-out query load; the last finishing query unloads the retired instance instead.
struct InstanceLifecycle {
    active_queries: usize,
    retired: bool,
    discarded_on_panic: bool,
    needs_unload: bool,
}

/// Daemon-lifetime counters of remote HTTP embedding traffic (§4.7).
#[derive(Default)]
struct RemoteCounters {
    requests_sent: AtomicU64,
    chars_sent: AtomicU64,
}

impl RemoteCounters {
    fn record_sent(&self, chars: usize) {
        self.requests_sent.fetch_add(1, Ordering::Relaxed);
        self.chars_sent.fetch_add(chars as u64, Ordering::Relaxed);
    }

    fn snapshot(&self) -> (u64, u64) {
        (
            self.requests_sent.load(Ordering::Relaxed),
            self.chars_sent.load(Ordering::Relaxed),
        )
    }
}

/// Concrete runtime behind a managed embedder: local models use `Embedder`, while online
/// providers use `HttpEmbedder` which requires a `VerifiedEgressTexts` proof (§4.7).
enum EmbedderRuntime {
    Local(Arc<dyn Embedder>),
    Remote(Arc<HttpEmbedder>),
}

impl EmbedderRuntime {
    fn local(&self) -> Option<&Arc<dyn Embedder>> {
        match self {
            Self::Local(emb) => Some(emb),
            Self::Remote(_) => None,
        }
    }

    fn remote(&self) -> Option<&Arc<HttpEmbedder>> {
        match self {
            Self::Local(_) => None,
            Self::Remote(http) => Some(http),
        }
    }

    fn unload(&self) -> bool {
        match self {
            Self::Local(emb) => unload_raw_embedder(emb),
            Self::Remote(_) => true,
        }
    }
}

struct ManagedEmbedder {
    generation: u64,
    runtime: EmbedderRuntime,
    lifecycle: Mutex<InstanceLifecycle>,
}

impl ManagedEmbedder {
    fn new_local(generation: u64, embedder: Arc<dyn Embedder>) -> Arc<Self> {
        Arc::new(Self {
            generation,
            runtime: EmbedderRuntime::Local(embedder),
            lifecycle: Mutex::new(InstanceLifecycle {
                active_queries: 0,
                retired: false,
                discarded_on_panic: false,
                needs_unload: false,
            }),
        })
    }

    fn new_remote(generation: u64, embedder: Arc<HttpEmbedder>) -> Arc<Self> {
        Arc::new(Self {
            generation,
            runtime: EmbedderRuntime::Remote(embedder),
            lifecycle: Mutex::new(InstanceLifecycle {
                active_queries: 0,
                retired: false,
                discarded_on_panic: false,
                needs_unload: false,
            }),
        })
    }
}

/// Shared reference to the active model installed/replaced/cleared exclusively by the worker thread.
#[derive(Clone)]
struct SharedModel {
    spec_id: String,
    dimensions: usize,
    threshold: Option<f64>,
    instance: Arc<ManagedEmbedder>,
    generation: u64,
    config_epoch: u64,
}

/// Active model configuration visible to query handlers without blocking on worker work.
#[derive(Clone, Default)]
enum ModelSlot {
    #[default]
    Off,
    AwaitingConsent,
    Configured {
        threshold: Option<f64>,
        model: Option<SharedModel>,
    },
}

/// Query-side error backoff state, independent of background backfill pauses (§4.6).
///
/// Keyed by `config_epoch` (not instance generation) so rebuilding an embedder after a panic
/// preserves query backoff until a config reload or model change clears it.
#[derive(Default)]
struct QueryHealth {
    config_epoch: u64,
    failures: u32,
    pause_reason: Option<String>,
    pause_until: Option<Instant>,
    retry_at_ms: Option<i64>,
}

/// Tracks model load/use timestamps across both backfill and query callers so idle unload waits
/// 60 s after backfill-only use or 10 min after query use (§4.6).
#[derive(Default)]
struct ModelUsage {
    generation: u64,
    loaded: bool,
    used_by_query: bool,
    changed: bool,
    active_queries: usize,
    last_used_at: Option<Instant>,
}

#[derive(Default)]
#[allow(clippy::struct_excessive_bools)]
struct WakeState {
    dirty: bool,
    reload_seq: u64,
    consent_seq: u64,
    cleanup_happened: bool,
    closing: bool,
    discard_generation: u64,
    need_embedder_for_query: bool,
    usage: ModelUsage,
}

#[cfg(test)]
struct SyncPauseHook {
    entered: std::sync::mpsc::Sender<()>,
    release: std::sync::mpsc::Receiver<()>,
}

#[cfg(test)]
struct AsyncPauseHook {
    entered: tokio::sync::oneshot::Sender<()>,
    release: tokio::sync::oneshot::Receiver<()>,
}

#[cfg(test)]
#[derive(Default)]
struct VectorTestHooks {
    after_refresh_read: Option<SyncPauseHook>,
    before_remote_sem_acquire: Option<AsyncPauseHook>,
}

struct Shared {
    cfg: VectorWorkerConfig,
    writer: WriterHandle,
    configured: AtomicBool,
    is_remote: AtomicBool,
    remote_spec_id: Mutex<Option<String>>,
    /// Highest consent revision ever observed (granted or revoked); updated strictly via `fetch_max`.
    consent_revision: AtomicI64,
    /// Highest revision at which consent was known to be revoked; updated strictly via `fetch_max`.
    revoked_revision: AtomicI64,
    /// Monotonic reload request/apply sequence numbers so remote queries stop immediately on reload.
    reload_requested_seq: AtomicU64,
    reload_applied_seq: AtomicU64,
    /// Monotonic consent change request/apply sequence numbers.
    consent_requested_seq: AtomicU64,
    consent_applied_seq: AtomicU64,
    remote_counters: RemoteCounters,
    model_slot: Mutex<ModelSlot>,
    model_event_tx: watch::Sender<u64>,
    query_health: Mutex<QueryHealth>,
    query_embed_sem: Arc<Semaphore>,
    vectors: Mutex<Option<VectorStore>>,
    wake_state: Mutex<WakeState>,
    wake_cv: Condvar,
    status_tx: watch::Sender<EmbeddingStatus>,
    reload_applied_tx: watch::Sender<u64>,
    consent_applied_tx: watch::Sender<u64>,
    #[cfg(test)]
    test_hooks: Mutex<VectorTestHooks>,
}

impl Shared {
    fn has_pending_reload(&self) -> bool {
        self.reload_requested_seq.load(Ordering::Acquire)
            != self.reload_applied_seq.load(Ordering::Acquire)
    }

    fn has_pending_consent(&self) -> bool {
        self.consent_requested_seq.load(Ordering::Acquire)
            != self.consent_applied_seq.load(Ordering::Acquire)
    }

    fn is_consent_currently_revoked(&self) -> bool {
        let latest = self.consent_revision.load(Ordering::Acquire);
        let revoked = self.revoked_revision.load(Ordering::Acquire);
        revoked >= 0 && revoked >= latest
    }

    fn is_consent_valid_for_revision(&self, rev: i64) -> bool {
        let latest = self.consent_revision.load(Ordering::Acquire);
        let revoked = self.revoked_revision.load(Ordering::Acquire);
        rev > revoked && (latest < 0 || rev >= latest)
    }

    fn is_remote_send_blocked(&self) -> bool {
        self.is_closing()
            || !self.configured.load(Ordering::Acquire)
            || !self.is_remote.load(Ordering::Acquire)
            || self.has_pending_reload()
            || self.has_pending_consent()
            || self.is_consent_currently_revoked()
    }
    fn publish_status(&self, next: EmbeddingStatus) {
        let _ = self.status_tx.send_if_modified(|cur| {
            let changed = *cur != next;
            *cur = next;
            changed
        });
    }

    fn notify_model_event(&self) {
        self.model_event_tx
            .send_modify(|seq| *seq = seq.saturating_add(1));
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

    fn is_closing_or_interrupted(&self, applied_reload: u64, applied_consent: u64) -> bool {
        let wake = self
            .wake_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        wake.closing || wake.reload_seq != applied_reload || wake.consent_seq != applied_consent
    }

    fn is_generation_discarded(&self, generation: u64) -> bool {
        self.wake_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .discard_generation
            >= generation
    }

    fn reset_usage(&self, generation: u64) {
        let mut wake = self
            .wake_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        wake.usage = ModelUsage {
            generation,
            loaded: false,
            used_by_query: false,
            changed: false,
            active_queries: 0,
            last_used_at: None,
        };
    }

    fn mark_backfill_used(&self, instance: &ManagedEmbedder) {
        // Strict lock order: `wake_state` -> `instance.lifecycle`.
        let mut wake = self
            .wake_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut lc = instance
            .lifecycle
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        lc.needs_unload = true;
        if wake.usage.generation == instance.generation {
            wake.usage.loaded = true;
            wake.usage.last_used_at = Some(Instant::now());
        }
    }

    fn record_query_success(&self, config_epoch: u64) {
        let mut health = self
            .query_health
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if health.config_epoch != config_epoch {
            return;
        }
        health.failures = 0;
        health.pause_reason = None;
        health.pause_until = None;
        health.retry_at_ms = None;
    }

    fn record_query_failure(&self, config_epoch: u64, reason: &'static str) {
        self.record_query_failure_with_min_delay(config_epoch, reason, None);
    }

    fn record_query_failure_with_min_delay(
        &self,
        config_epoch: u64,
        reason: &'static str,
        min_delay: Option<Duration>,
    ) {
        let mut health = self
            .query_health
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if health.config_epoch != config_epoch {
            return;
        }
        health.failures = health.failures.saturating_add(1);
        let delay = retry_delay(
            health.failures,
            self.cfg.query_retry_initial,
            self.cfg.query_retry_max,
        )
        .max(min_delay.unwrap_or(Duration::ZERO))
        .min(MAX_RETRY_AFTER_CAP);
        let delay_ms = i64::try_from(delay.as_millis()).unwrap_or(i64::MAX);
        health.pause_reason = Some(reason.to_owned());
        health.pause_until = Some(Instant::now() + delay);
        health.retry_at_ms = Some(self.cfg.now_ms().saturating_add(delay_ms));
    }

    fn report_query_panic(&self, generation: u64, config_epoch: u64) {
        self.record_query_failure(config_epoch, EMBEDDER_PANICKED);
        self.wake(|wake| {
            wake.discard_generation = wake.discard_generation.max(generation);
        });
    }

    fn is_query_paused(&self) -> bool {
        let health = self
            .query_health
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        health
            .pause_until
            .is_some_and(|until| Instant::now() < until)
    }

    fn reset_query_health(&self, config_epoch: u64) {
        let mut health = self
            .query_health
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *health = QueryHealth {
            config_epoch,
            ..QueryHealth::default()
        };
    }

    fn current_query_state(&self, worker_state: &EmbeddingState) -> Option<EmbeddingQueryState> {
        if matches!(
            worker_state,
            EmbeddingState::Off
                | EmbeddingState::ConfigInvalid { .. }
                | EmbeddingState::AwaitingConsent
        ) {
            return None;
        }
        let slot = self
            .model_slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match slot {
            ModelSlot::Off => match worker_state {
                EmbeddingState::Paused {
                    reason,
                    retry_at_ms,
                } => Some(EmbeddingQueryState::Paused {
                    reason: reason.clone(),
                    retry_at_ms: *retry_at_ms,
                }),
                _ => None,
            },
            ModelSlot::AwaitingConsent => None,
            ModelSlot::Configured {
                threshold: None, ..
            } => Some(EmbeddingQueryState::Uncalibrated),
            ModelSlot::Configured {
                threshold: Some(_),
                model,
            } => {
                let health = self
                    .query_health
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if let Some(until) = health.pause_until
                    && Instant::now() < until
                {
                    return Some(EmbeddingQueryState::Paused {
                        reason: health
                            .pause_reason
                            .clone()
                            .unwrap_or_else(|| "query_error".to_owned()),
                        retry_at_ms: health.retry_at_ms,
                    });
                }
                drop(health);
                if model.is_some() {
                    return Some(EmbeddingQueryState::Ready);
                }
                match worker_state {
                    EmbeddingState::Paused {
                        reason,
                        retry_at_ms,
                    } => Some(EmbeddingQueryState::Paused {
                        reason: reason.clone(),
                        retry_at_ms: *retry_at_ms,
                    }),
                    _ => Some(EmbeddingQueryState::Ready),
                }
            }
        }
    }
}

struct QueryModelGuard<'a> {
    shared: &'a Shared,
    instance: Arc<ManagedEmbedder>,
    used_by_query: bool,
    panicked: bool,
}

impl<'a> QueryModelGuard<'a> {
    /// Enter a query model call, refusing if the worker already retired this instance.
    ///
    /// Entering the model call immediately marks the instance as loaded/needing unload regardless
    /// of whether inference succeeds or fails, so weights loaded before an error are still
    /// reclaimed on idle or teardown. Only successful or timed-out calls extend the idle window to
    /// the longer `query_idle_unload` duration.
    fn enter(shared: &'a Shared, instance: Arc<ManagedEmbedder>) -> Option<Self> {
        // Strict lock order: `wake_state` -> `instance.lifecycle`.
        let mut wake = shared
            .wake_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut lc = instance
            .lifecycle
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if lc.retired {
            return None;
        }
        lc.active_queries = lc.active_queries.saturating_add(1);
        lc.needs_unload = true;
        if wake.usage.generation == instance.generation {
            wake.usage.active_queries = wake.usage.active_queries.saturating_add(1);
            wake.usage.loaded = true;
            wake.usage.last_used_at = Some(Instant::now());
        }
        drop(lc);
        drop(wake);
        Some(Self {
            shared,
            instance,
            used_by_query: false,
            panicked: false,
        })
    }

    fn mark_query_warm(&mut self) {
        self.used_by_query = true;
    }

    fn mark_panicked(&mut self) {
        self.panicked = true;
    }
}

impl Drop for QueryModelGuard<'_> {
    fn drop(&mut self) {
        let should_unload = {
            // Strict lock order: `wake_state` -> `instance.lifecycle`.
            let mut wake = self
                .shared
                .wake_state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let mut lc = self
                .instance
                .lifecycle
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            lc.active_queries = lc.active_queries.saturating_sub(1);
            if self.panicked {
                lc.discarded_on_panic = true;
            }
            let unload =
                lc.retired && lc.active_queries == 0 && lc.needs_unload && !lc.discarded_on_panic;
            if unload {
                lc.needs_unload = false;
            }
            if wake.usage.generation == self.instance.generation {
                wake.usage.active_queries = wake.usage.active_queries.saturating_sub(1);
                if !self.panicked {
                    wake.usage.loaded = true;
                    if self.used_by_query {
                        wake.usage.used_by_query = true;
                    }
                    wake.usage.last_used_at = Some(Instant::now());
                }
                wake.usage.changed = true;
            }
            drop(lc);
            self.shared.wake_cv.notify_one();
            unload
        };
        if should_unload {
            let _ = self.instance.runtime.unload();
        }
    }
}

/// Outcome of preparing semantic query candidates before entering the read-only SQLite pool (§4.6).
pub(crate) enum PreparedSemantic {
    /// Embedding is not configured (or config is invalid): follow the exact baseline path.
    Disabled,
    /// Embedding is configured, but semantic retrieval could not run for this request.
    Fallback,
    /// Query vectors were computed and matched against the active vector store.
    Ready {
        spec_id: String,
        threshold: f64,
        hits: Vec<VectorHit>,
    },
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
#[allow(clippy::too_many_lines)]
pub(crate) fn spawn(
    config: &DaemonConfig,
    identity: StoreIdentity,
    writer: &WriterHandle,
) -> Result<(VectorHandle, VectorThread), io::Error> {
    let worker_cfg = VectorWorkerConfig::from_daemon(config, identity);
    let initial_choice = read_embedding_config(&worker_cfg.paths);
    let initially_configured = matches!(
        initial_choice,
        EmbeddingChoice::Builtin(_) | EmbeddingChoice::OpenAiCompatible(_)
    );
    let initially_remote = matches!(initial_choice, EmbeddingChoice::OpenAiCompatible(_));
    let initial_remote_spec_id = match &initial_choice {
        EmbeddingChoice::OpenAiCompatible(cfg) => Some(cfg.spec().id()),
        _ => None,
    };
    let initial_status = match &initial_choice {
        EmbeddingChoice::Off => EmbeddingStatus::off(),
        EmbeddingChoice::Invalid { reason } => EmbeddingStatus::config_invalid(*reason),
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
            query_state: Some(if model.similarity_threshold.is_some() {
                EmbeddingQueryState::Ready
            } else {
                EmbeddingQueryState::Uncalibrated
            }),
            remote: None,
            reload_applied: None,
        },
        EmbeddingChoice::OpenAiCompatible(cfg) => EmbeddingStatus {
            state: EmbeddingState::AwaitingConsent,
            model: Some(cfg.model.clone()),
            dimensions: Some(cfg.dimensions),
            vectors_stored: 0,
            entities_stored: 0,
            pending_memories: 0,
            pending_events: 0,
            skipped_entities: 0,
            file_bytes: 0,
            query_state: None,
            remote: Some(EmbeddingRemoteStatus {
                host: cfg.host.clone(),
                spec_id: Some(cfg.spec().id()),
                consented: false,
                allowed_projects: 0,
                include_events: false,
                withheld_unapproved: 0,
                withheld_secret: 0,
                requests_sent: 0,
                chars_sent: 0,
            }),
            reload_applied: None,
        },
    };
    let (status_tx, _) = watch::channel(initial_status);
    let (reload_applied_tx, _) = watch::channel(0u64);
    let (consent_applied_tx, _) = watch::channel(0u64);
    let (model_event_tx, _) = watch::channel(0u64);

    let shared = Arc::new(Shared {
        cfg: worker_cfg,
        writer: writer.clone(),
        configured: AtomicBool::new(initially_configured),
        is_remote: AtomicBool::new(initially_remote),
        remote_spec_id: Mutex::new(initial_remote_spec_id),
        consent_revision: AtomicI64::new(-1),
        revoked_revision: AtomicI64::new(-1),
        reload_requested_seq: AtomicU64::new(0),
        reload_applied_seq: AtomicU64::new(0),
        consent_requested_seq: AtomicU64::new(0),
        consent_applied_seq: AtomicU64::new(0),
        remote_counters: RemoteCounters::default(),
        model_slot: Mutex::new(if initially_remote {
            ModelSlot::AwaitingConsent
        } else {
            ModelSlot::Off
        }),
        model_event_tx,
        query_health: Mutex::new(QueryHealth::default()),
        query_embed_sem: Arc::new(Semaphore::new(1)),
        vectors: Mutex::new(None),
        wake_state: Mutex::new(WakeState {
            dirty: true,
            reload_seq: 0,
            consent_seq: 0,
            cleanup_happened: false,
            closing: false,
            discard_generation: 0,
            need_embedder_for_query: false,
            usage: ModelUsage::default(),
        }),
        wake_cv: Condvar::new(),
        status_tx,
        reload_applied_tx,
        consent_applied_tx,
        #[cfg(test)]
        test_hooks: Mutex::new(VectorTestHooks::default()),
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
    /// Lock-free check of whether an embedding model (local or online) is currently configured.
    pub(crate) fn is_configured(&self) -> bool {
        self.shared.configured.load(Ordering::Acquire)
    }

    /// Fast check returning the active remote provider's `spec_id`, or `None` immediately (one
    /// atomic load) for disabled or built-in local models so local recall adds zero overhead (§4.7).
    pub(crate) fn remote_spec_id(&self) -> Option<String> {
        if !self.shared.is_remote.load(Ordering::Acquire) {
            return None;
        }
        self.shared
            .remote_spec_id
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Notify the worker immediately after `embedding_consent_set` commits on the writer thread.
    pub(crate) fn notify_consent_updated(&self, new_revision: i64) {
        self.shared
            .consent_revision
            .fetch_max(new_revision, Ordering::AcqRel);
        self.shared.wake(|wake| {
            wake.consent_seq = wake.consent_seq.saturating_add(1);
            wake.dirty = true;
            self.shared
                .consent_requested_seq
                .store(wake.consent_seq, Ordering::Release);
        });
        self.shared.notify_model_event();
    }

    /// Notify the worker immediately after `embedding_consent_revoke` commits on the writer thread.
    ///
    /// Detaches any remote query model slot synchronously so no new remote query can start even
    /// before the worker thread wakes up (§4.7).
    pub(crate) fn notify_consent_revoked(&self, new_revision: i64) {
        self.shared
            .consent_revision
            .fetch_max(new_revision, Ordering::AcqRel);
        self.shared
            .revoked_revision
            .fetch_max(new_revision, Ordering::AcqRel);
        if self.shared.is_remote.load(Ordering::Acquire) {
            *self
                .shared
                .model_slot
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = ModelSlot::AwaitingConsent;
        }
        self.shared.wake(|wake| {
            wake.consent_seq = wake.consent_seq.saturating_add(1);
            wake.dirty = true;
            self.shared
                .consent_requested_seq
                .store(wake.consent_seq, Ordering::Release);
        });
        self.shared.notify_model_event();
    }

    /// Non-blocking snapshot of the latest published embedding status (with live query state and
    /// daemon-lifetime remote counters).
    pub(crate) fn status(&self) -> EmbeddingStatus {
        let mut status = self.shared.status_tx.borrow().clone();
        if let Some(qs) = self.shared.current_query_state(&status.state) {
            status.query_state = Some(qs);
        } else if matches!(
            status.state,
            EmbeddingState::Off
                | EmbeddingState::ConfigInvalid { .. }
                | EmbeddingState::AwaitingConsent
        ) {
            status.query_state = None;
        }
        if let Some(ref mut remote) = status.remote {
            let (reqs, chars) = self.shared.remote_counters.snapshot();
            remote.requests_sent = reqs;
            remote.chars_sent = chars;
        }
        status
    }

    /// Compute query vectors and scan the active vector store on a single blocking task without
    /// holding `vectors_lock` across model inference or truth-store reads (§4.6).
    ///
    /// Queueing, model rebuild/load, embedding, `vectors_lock` acquisition, and vector scanning
    /// all share the same `query_timeout` deadline, and the single-in-flight permit stays held
    /// until the blocking task finishes scanning.
    ///
    /// When no embedding model is configured, returns [`PreparedSemantic::Disabled`] immediately
    /// without taking any locks or spawning blocking tasks.
    #[allow(clippy::too_many_lines)]
    pub(crate) async fn prepare_semantic_recall(&self, queries: &[String]) -> PreparedSemantic {
        if !self.shared.configured.load(Ordering::Acquire) {
            return PreparedSemantic::Disabled;
        }

        // Fast reject before queueing when uncalibrated, query-paused, or worker-paused without a model.
        {
            let slot = self
                .shared
                .model_slot
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            match slot {
                ModelSlot::Off => {
                    return if self.shared.configured.load(Ordering::Acquire) {
                        PreparedSemantic::Fallback
                    } else {
                        PreparedSemantic::Disabled
                    };
                }
                ModelSlot::AwaitingConsent
                | ModelSlot::Configured {
                    threshold: None, ..
                } => return PreparedSemantic::Fallback,
                ModelSlot::Configured {
                    threshold: Some(_),
                    model: None,
                } => {
                    if matches!(
                        self.shared.status_tx.borrow().state,
                        EmbeddingState::Paused { .. }
                    ) {
                        return PreparedSemantic::Fallback;
                    }
                }
                ModelSlot::Configured {
                    threshold: Some(_),
                    model: Some(_),
                } => {}
            }
        }
        if self.shared.is_query_paused() {
            return PreparedSemantic::Fallback;
        }

        let non_blank: Vec<(usize, String)> = queries
            .iter()
            .enumerate()
            .filter(|(_, q)| !q.trim().is_empty())
            .map(|(idx, q)| (idx, q.clone()))
            .collect();
        if non_blank.is_empty() {
            return PreparedSemantic::Fallback;
        }

        let started = Instant::now();
        let std_deadline = started + self.shared.cfg.query_timeout;
        let tokio_deadline = tokio::time::Instant::from_std(std_deadline);

        // Allow at most one in-flight query embed+scan at a time; a timed-out blocking task keeps
        // its permit until both embed and scan finish so work never piles up (§4.6).
        let Ok(Ok(permit)) = tokio::time::timeout_at(
            tokio_deadline,
            Arc::clone(&self.shared.query_embed_sem).acquire_owned(),
        )
        .await
        else {
            warn!(
                code = "query_embed_timeout",
                elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                "semantic query timed out waiting for embedder permit"
            );
            return PreparedSemantic::Fallback;
        };

        if !self.shared.configured.load(Ordering::Acquire) {
            return PreparedSemantic::Disabled;
        }
        if self.shared.is_query_paused() {
            return PreparedSemantic::Fallback;
        }

        let model = match self
            .acquire_active_model(tokio_deadline, started, false)
            .await
        {
            AcquireModelOutcome::Ready(m) => m,
            AcquireModelOutcome::Disabled => return PreparedSemantic::Disabled,
            AcquireModelOutcome::Fallback => return PreparedSemantic::Fallback,
        };
        let Some(threshold) = model.threshold else {
            return PreparedSemantic::Fallback;
        };

        if Instant::now() >= std_deadline {
            warn!(
                code = "query_embed_timeout",
                elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                "semantic query timed out before starting embedding"
            );
            return PreparedSemantic::Fallback;
        }

        let shared_for_task = Arc::clone(&self.shared);
        let instance = Arc::clone(&model.instance);
        let dimensions = model.dimensions;
        let generation = model.generation;
        let config_epoch = model.config_epoch;
        let expected_spec_id = model.spec_id.clone();
        let texts_owned: Vec<String> = non_blank.iter().map(|(_, t)| t.clone()).collect();
        let orig_indices: Vec<usize> = non_blank.into_iter().map(|(i, _)| i).collect();

        let mut query_task = tokio::task::spawn_blocking(move || {
            let _permit = permit;

            // 1. Compute query vectors under the per-instance query guard.
            let query_vectors = {
                let Some(mut usage) =
                    QueryModelGuard::enter(&shared_for_task, Arc::clone(&instance))
                else {
                    return Err(QueryTaskError::Retired);
                };
                let Some(local_embedder) = instance.runtime.local() else {
                    return Err(QueryTaskError::Retired);
                };
                let query_slices: Vec<&str> = texts_owned.iter().map(String::as_str).collect();
                let res =
                    embed_query_checked(local_embedder, &query_slices, dimensions, std_deadline);
                match res {
                    Ok(vectors) => {
                        usage.mark_query_warm();
                        shared_for_task.record_query_success(config_epoch);
                        vectors
                    }
                    Err(QueryEmbedError::Timeout) => {
                        // Cold load may complete in the background so the next query can reuse it.
                        usage.mark_query_warm();
                        return Err(QueryTaskError::Timeout);
                    }
                    Err(QueryEmbedError::Failed(reason)) => {
                        shared_for_task.record_query_failure(config_epoch, reason);
                        return Err(QueryTaskError::EmbedFailed(reason));
                    }
                    Err(QueryEmbedError::Panicked) => {
                        usage.mark_panicked();
                        shared_for_task.report_query_panic(generation, config_epoch);
                        return Err(QueryTaskError::EmbedPanicked);
                    }
                }
            }; // Drop `QueryModelGuard` (and unload if retired) before taking `vectors_lock`.

            if Instant::now() >= std_deadline {
                return Err(QueryTaskError::Timeout);
            }
            if shared_for_task.is_closing() {
                return Err(QueryTaskError::ScanUnavailable("shutting_down"));
            }

            // 2. Acquire `vectors_lock` and scan under the same shared deadline.
            let slot = shared_for_task
                .vectors
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if Instant::now() >= std_deadline {
                return Err(QueryTaskError::Timeout);
            }
            let Some(store) = slot.as_ref() else {
                return Err(QueryTaskError::ScanUnavailable("vector_store_unavailable"));
            };
            // Never compare query vectors computed by an older model against a new vector store (§4.6).
            if store.spec_id() != expected_spec_id {
                return Err(QueryTaskError::ScanUnavailable("vector_spec_mismatch"));
            }
            match store.search(&query_vectors, threshold, Some(std_deadline)) {
                Ok(mut hits) => {
                    for hit in &mut hits {
                        if let Some(&orig_idx) = orig_indices.get(hit.query_index) {
                            hit.query_index = orig_idx;
                        }
                    }
                    Ok(hits)
                }
                Err(StoreError::VectorStore {
                    reason: "deadline_exceeded",
                }) => Err(QueryTaskError::Timeout),
                Err(err) => Err(QueryTaskError::ScanUnavailable(store_error_code(&err))),
            }
        });

        match tokio::time::timeout_at(tokio_deadline, &mut query_task).await {
            Ok(Ok(Ok(hits))) => {
                debug!(
                    hits = hits.len(),
                    elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                    "semantic query scan completed"
                );
                PreparedSemantic::Ready {
                    spec_id: model.spec_id,
                    threshold,
                    hits,
                }
            }
            Ok(Ok(Err(QueryTaskError::Timeout))) | Err(_) => {
                warn!(
                    code = "query_embed_timeout",
                    elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                    "semantic query timed out"
                );
                PreparedSemantic::Fallback
            }
            Ok(Ok(Err(QueryTaskError::Retired))) => {
                warn!(
                    code = "model_retired",
                    elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                    "semantic query model was retired before execution"
                );
                PreparedSemantic::Fallback
            }
            Ok(Ok(Err(QueryTaskError::EmbedFailed(reason)))) => {
                warn!(
                    code = reason,
                    elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                    "semantic query embedding failed"
                );
                PreparedSemantic::Fallback
            }
            Ok(Ok(Err(QueryTaskError::EmbedPanicked))) => {
                warn!(
                    code = EMBEDDER_PANICKED,
                    elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                    "semantic query embedding panicked"
                );
                PreparedSemantic::Fallback
            }
            Ok(Ok(Err(QueryTaskError::ScanUnavailable(reason)))) => {
                warn!(
                    code = reason,
                    elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                    "semantic vector scan unavailable"
                );
                PreparedSemantic::Fallback
            }
            Ok(Err(_)) => {
                warn!(
                    code = "vector_query_task_panicked",
                    elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                    "semantic query task failed"
                );
                PreparedSemantic::Fallback
            }
        }
    }

    /// Compute remote query vectors and scan the active vector store (§4.7).
    ///
    /// Performs an early-exit authorization check before queueing, then re-runs live
    /// `authorize_query_batch` on `readers` AFTER acquiring the single-in-flight permit and active
    /// model, right before dispatching `http.embed` — never holding `vectors_lock` across truth
    /// reads or HTTP requests, all within the shared `query_timeout` deadline.
    #[allow(clippy::too_many_lines)]
    pub(crate) async fn prepare_remote_semantic_recall(
        &self,
        readers: &ReaderPool,
        project_check: QueryProjectCheck,
        queries: &[String],
    ) -> PreparedSemantic {
        if !self.shared.configured.load(Ordering::Acquire) {
            return PreparedSemantic::Disabled;
        }
        if self.shared.is_remote_send_blocked() || self.shared.is_query_paused() {
            return PreparedSemantic::Fallback;
        }
        if queries.iter().all(|q| q.trim().is_empty()) {
            return PreparedSemantic::Fallback;
        }

        let started = Instant::now();
        let std_deadline = started + self.shared.cfg.query_timeout;
        let tokio_deadline = tokio::time::Instant::from_std(std_deadline);

        // Early-exit check before queueing so obviously unauthorized queries fall back without
        // waiting behind another in-flight query.
        let Some(initial_spec_id) = self.remote_spec_id() else {
            return PreparedSemantic::Fallback;
        };
        let early_check = project_check.clone();
        let early_queries = queries.to_vec();
        match tokio::time::timeout_at(
            tokio_deadline,
            readers.with_truth(move |truth| {
                Ok(authorize_query_batch(
                    truth,
                    &initial_spec_id,
                    &early_check,
                    &early_queries,
                ))
            }),
        )
        .await
        {
            Ok(Ok(Some(_))) => {}
            Ok(Ok(None) | Err(_)) => return PreparedSemantic::Fallback,
            Err(_) => {
                warn!(
                    code = "query_embed_timeout",
                    elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                    "remote semantic query timed out during early authorization"
                );
                return PreparedSemantic::Fallback;
            }
        }

        #[cfg(test)]
        {
            let hook = self
                .shared
                .test_hooks
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .before_remote_sem_acquire
                .take();
            if let Some(h) = hook {
                let _ = h.entered.send(());
                let _ = h.release.await;
            }
        }

        let Ok(Ok(permit)) = tokio::time::timeout_at(
            tokio_deadline,
            Arc::clone(&self.shared.query_embed_sem).acquire_owned(),
        )
        .await
        else {
            warn!(
                code = "query_embed_timeout",
                elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                "remote semantic query timed out waiting for embedder permit"
            );
            return PreparedSemantic::Fallback;
        };

        if !self.shared.configured.load(Ordering::Acquire) {
            return PreparedSemantic::Disabled;
        }
        if self.shared.is_remote_send_blocked() || self.shared.is_query_paused() {
            return PreparedSemantic::Fallback;
        }

        let model = match self
            .acquire_active_model(tokio_deadline, started, true)
            .await
        {
            AcquireModelOutcome::Ready(m) => m,
            AcquireModelOutcome::Disabled => return PreparedSemantic::Disabled,
            AcquireModelOutcome::Fallback => return PreparedSemantic::Fallback,
        };
        let Some(threshold) = model.threshold else {
            return PreparedSemantic::Fallback;
        };
        if model.instance.runtime.remote().is_none() || self.shared.is_remote_send_blocked() {
            return PreparedSemantic::Fallback;
        }
        if Instant::now() >= std_deadline {
            warn!(
                code = "query_embed_timeout",
                elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                "remote semantic query timed out before pre-send authorization"
            );
            return PreparedSemantic::Fallback;
        }

        // Authoritative live re-check AFTER acquiring permit & model, right before `http.embed`
        // (and without holding `vectors_lock`), within the same 1.5 s deadline (§4.7).
        let spec_id_for_auth = model.spec_id.clone();
        let queries_for_auth = queries.to_vec();
        let authorized = match tokio::time::timeout_at(
            tokio_deadline,
            readers.with_truth(move |truth| {
                Ok(authorize_query_batch(
                    truth,
                    &spec_id_for_auth,
                    &project_check,
                    &queries_for_auth,
                ))
            }),
        )
        .await
        {
            Ok(Ok(Some(batch))) => batch,
            Ok(Ok(None) | Err(_)) => return PreparedSemantic::Fallback,
            Err(_) => {
                warn!(
                    code = "query_embed_timeout",
                    elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                    "remote semantic query timed out during pre-send authorization"
                );
                return PreparedSemantic::Fallback;
            }
        };

        if model.spec_id != authorized.verified.spec_id()
            || self.shared.is_remote_send_blocked()
            || !self
                .shared
                .is_consent_valid_for_revision(authorized.verified.consent_revision())
        {
            return PreparedSemantic::Fallback;
        }
        if Instant::now() >= std_deadline {
            warn!(
                code = "query_embed_timeout",
                elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                "remote semantic query timed out before dispatching HTTP request"
            );
            return PreparedSemantic::Fallback;
        }

        let shared_for_task = Arc::clone(&self.shared);
        let instance = Arc::clone(&model.instance);
        let config_epoch = model.config_epoch;
        let expected_spec_id = model.spec_id.clone();
        let orig_indices = authorized.orig_indices;
        let verified = authorized.verified;

        let mut query_task = tokio::task::spawn_blocking(move || {
            let _permit = permit;

            if shared_for_task.is_remote_send_blocked()
                || !shared_for_task.is_consent_valid_for_revision(verified.consent_revision())
            {
                return Err(QueryTaskError::Retired);
            }

            let Some(http) = instance.runtime.remote() else {
                return Err(QueryTaskError::Retired);
            };
            let query_vectors = match http.embed_with_meter(&verified, std_deadline, || {
                shared_for_task
                    .remote_counters
                    .record_sent(verified.total_chars());
            }) {
                Ok(vectors) => {
                    shared_for_task.record_query_success(config_epoch);
                    vectors
                }
                Err(HttpEmbedError::Timeout) => return Err(QueryTaskError::Timeout),
                Err(HttpEmbedError::RateLimited { retry_after }) => {
                    shared_for_task.record_query_failure_with_min_delay(
                        config_epoch,
                        "http_rate_limited",
                        retry_after,
                    );
                    return Err(QueryTaskError::EmbedFailed("http_rate_limited"));
                }
                Err(err) => {
                    let code = err.code();
                    shared_for_task.record_query_failure(config_epoch, code);
                    return Err(QueryTaskError::EmbedFailed(code));
                }
            };

            if Instant::now() >= std_deadline {
                return Err(QueryTaskError::Timeout);
            }
            if shared_for_task.is_closing() {
                return Err(QueryTaskError::ScanUnavailable("shutting_down"));
            }

            let slot = shared_for_task
                .vectors
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if Instant::now() >= std_deadline {
                return Err(QueryTaskError::Timeout);
            }
            let Some(store) = slot.as_ref() else {
                return Err(QueryTaskError::ScanUnavailable("vector_store_unavailable"));
            };
            if store.spec_id() != expected_spec_id {
                return Err(QueryTaskError::ScanUnavailable("vector_spec_mismatch"));
            }
            match store.search(&query_vectors, threshold, Some(std_deadline)) {
                Ok(mut hits) => {
                    for hit in &mut hits {
                        if let Some(&orig_idx) = orig_indices.get(hit.query_index) {
                            hit.query_index = orig_idx;
                        }
                    }
                    Ok(hits)
                }
                Err(StoreError::VectorStore {
                    reason: "deadline_exceeded",
                }) => Err(QueryTaskError::Timeout),
                Err(err) => Err(QueryTaskError::ScanUnavailable(store_error_code(&err))),
            }
        });

        match tokio::time::timeout_at(tokio_deadline, &mut query_task).await {
            Ok(Ok(Ok(hits))) => {
                debug!(
                    hits = hits.len(),
                    elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                    "remote semantic query scan completed"
                );
                PreparedSemantic::Ready {
                    spec_id: model.spec_id,
                    threshold,
                    hits,
                }
            }
            Ok(Ok(Err(QueryTaskError::Timeout))) | Err(_) => {
                warn!(
                    code = "query_embed_timeout",
                    elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                    "remote semantic query timed out"
                );
                PreparedSemantic::Fallback
            }
            Ok(Ok(Err(QueryTaskError::Retired))) => PreparedSemantic::Fallback,
            Ok(Ok(Err(QueryTaskError::EmbedFailed(reason)))) => {
                warn!(
                    code = reason,
                    elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                    "remote semantic query embedding failed"
                );
                PreparedSemantic::Fallback
            }
            Ok(Ok(Err(QueryTaskError::EmbedPanicked))) => {
                warn!(
                    code = EMBEDDER_PANICKED,
                    elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                    "remote semantic query embedding panicked"
                );
                PreparedSemantic::Fallback
            }
            Ok(Ok(Err(QueryTaskError::ScanUnavailable(reason)))) => {
                warn!(
                    code = reason,
                    elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                    "remote semantic vector scan unavailable"
                );
                PreparedSemantic::Fallback
            }
            Ok(Err(_)) => {
                warn!(
                    code = "vector_query_task_panicked",
                    elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                    "remote semantic query task failed"
                );
                PreparedSemantic::Fallback
            }
        }
    }

    async fn acquire_active_model(
        &self,
        deadline: tokio::time::Instant,
        started: Instant,
        remote_only: bool,
    ) -> AcquireModelOutcome {
        let mut event_rx = self.shared.model_event_tx.subscribe();
        let mut requested_rebuild = false;

        loop {
            if !self.shared.configured.load(Ordering::Acquire) {
                return AcquireModelOutcome::Disabled;
            }
            if self.shared.is_closing() || self.shared.is_query_paused() {
                return AcquireModelOutcome::Fallback;
            }
            if remote_only && self.shared.is_remote_send_blocked() {
                return AcquireModelOutcome::Fallback;
            }

            let slot = self
                .shared
                .model_slot
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            match slot {
                ModelSlot::Off => {
                    return if self.shared.configured.load(Ordering::Acquire) {
                        AcquireModelOutcome::Fallback
                    } else {
                        AcquireModelOutcome::Disabled
                    };
                }
                ModelSlot::AwaitingConsent
                | ModelSlot::Configured {
                    threshold: None, ..
                } => return AcquireModelOutcome::Fallback,
                ModelSlot::Configured {
                    threshold: Some(_),
                    model: Some(m),
                } if !self.shared.is_generation_discarded(m.generation) => {
                    return AcquireModelOutcome::Ready(m);
                }
                ModelSlot::Configured {
                    threshold: Some(_), ..
                } => {
                    if matches!(
                        self.shared.status_tx.borrow().state,
                        EmbeddingState::Paused { .. }
                    ) {
                        return AcquireModelOutcome::Fallback;
                    }
                    if !requested_rebuild {
                        requested_rebuild = true;
                        self.shared.wake(|wake| wake.need_embedder_for_query = true);
                    }
                }
            }

            match tokio::time::timeout_at(deadline, event_rx.changed()).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) => return AcquireModelOutcome::Fallback,
                Err(_) => {
                    warn!(
                        code = "query_embed_timeout",
                        elapsed_ms =
                            u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                        "semantic query timed out waiting for model rebuild"
                    );
                    return AcquireModelOutcome::Fallback;
                }
            }
        }
    }

    /// Ask the worker to re-read `config.toml`, clear pause/skip counters, and apply any change.
    ///
    /// For an active remote provider, immediately blocks new remote requests until the worker
    /// finishes applying the new configuration, even if a slow batch exceeds the 2 s wait cap
    /// (§4.7). Built-in local models keep their existing behavior unchanged.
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
            self.shared
                .reload_requested_seq
                .store(seq, Ordering::Release);
            self.shared.wake_cv.notify_one();
            seq
        };

        if self.shared.is_remote.load(Ordering::Acquire) {
            *self
                .shared
                .model_slot
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = ModelSlot::AwaitingConsent;
            self.shared.notify_model_event();
        }

        let applied = matches!(
            tokio::time::timeout(RELOAD_WAIT_CAP, async {
                applied_rx.wait_for(|&applied| applied >= target_seq).await
            })
            .await,
            Ok(Ok(_))
        );

        let mut status = self.status();
        status.reload_applied = Some(applied);
        status
    }

    /// Wait briefly for the worker thread to observe the latest consent update/revocation so
    /// immediate `status` or `recall` calls see the updated state without races.
    pub(crate) async fn sync_consent_applied(&self) {
        let mut applied_rx = self.shared.consent_applied_tx.subscribe();
        let target_seq = self
            .shared
            .wake_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .consent_seq;
        let _ = tokio::time::timeout(RELOAD_WAIT_CAP, async {
            let _ = applied_rx.wait_for(|&applied| applied >= target_seq).await;
        })
        .await;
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

enum AcquireModelOutcome {
    Ready(SharedModel),
    Disabled,
    Fallback,
}

enum QueryTaskError {
    Timeout,
    Retired,
    EmbedFailed(&'static str),
    EmbedPanicked,
    ScanUnavailable(&'static str),
}

impl VectorThread {
    pub(crate) fn shut_down(self) {
        self.watcher_task.abort();
        self.shared.wake(|wake| wake.closing = true);
        self.shared.notify_model_event();
        if self.thread.join().is_err() {
            error!(
                code = "vector_thread_panicked",
                "the vector worker thread panicked"
            );
        }
    }
}

#[derive(Clone)]
enum ActiveProvider {
    Builtin(&'static BuiltinModel),
    Remote(OpenAiCompatibleConfig),
}

impl ActiveProvider {
    fn model_name(&self) -> &str {
        match self {
            Self::Builtin(m) => m.name,
            Self::Remote(cfg) => &cfg.model,
        }
    }

    fn similarity_threshold(&self) -> Option<f64> {
        match self {
            Self::Builtin(m) => m.similarity_threshold,
            Self::Remote(cfg) => Some(cfg.min_similarity),
        }
    }

    fn is_remote(&self) -> bool {
        matches!(self, Self::Remote(_))
    }

    fn remote_host(&self) -> Option<&str> {
        match self {
            Self::Builtin(_) => None,
            Self::Remote(cfg) => Some(&cfg.host),
        }
    }

    fn same_target(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Builtin(a), Self::Builtin(b)) => a.name == b.name,
            (Self::Remote(a), Self::Remote(b)) => a == b,
            _ => false,
        }
    }
}

struct ActiveModel {
    provider: ActiveProvider,
    spec: EmbedSpec,
    spec_id: String,
    embedder: Option<Arc<ManagedEmbedder>>,
    generation: u64,
    other_stores_pruned: bool,
    active_grant: Option<EgressGrant>,
}

struct WorkerState {
    choice: EmbeddingChoice,
    active: Option<ActiveModel>,
    truth_ro: Option<TruthStore>,
    last_progress: VectorProgress,
    active_run: bool,
    next_generation: u64,
    config_epoch: u64,
    pause_until: Option<Instant>,
    pause_failures: u32,
    paused_on_generation: Option<u64>,
    reopened_once: bool,
    applied_reload_seq: u64,
    applied_consent_seq: u64,
    requeue_withheld_on_next_sync: bool,
}

impl WorkerState {
    fn new() -> Self {
        Self {
            choice: EmbeddingChoice::Off,
            active: None,
            truth_ro: None,
            last_progress: VectorProgress::default(),
            active_run: false,
            next_generation: 1,
            config_epoch: 0,
            pause_until: None,
            pause_failures: 0,
            paused_on_generation: None,
            reopened_once: false,
            applied_reload_seq: 0,
            applied_consent_seq: 0,
            requeue_withheld_on_next_sync: false,
        }
    }

    fn alloc_generation(&mut self) -> u64 {
        let gen_id = self.next_generation;
        self.next_generation = self.next_generation.saturating_add(1);
        gen_id
    }

    fn advance_config_epoch(&mut self, shared: &Shared) -> u64 {
        self.config_epoch = self.config_epoch.saturating_add(1);
        shared.reset_query_health(self.config_epoch);
        self.config_epoch
    }

    fn remote_status(&self, shared: &Shared) -> Option<EmbeddingRemoteStatus> {
        let (host, spec_id, grant) = match &self.active {
            Some(active) => (
                active.provider.remote_host()?,
                active.spec_id.clone(),
                active.active_grant.as_ref(),
            ),
            None => match &self.choice {
                EmbeddingChoice::OpenAiCompatible(cfg) => {
                    (cfg.host.as_str(), cfg.spec().id(), None)
                }
                _ => return None,
            },
        };
        let (requests_sent, chars_sent) = shared.remote_counters.snapshot();
        Some(EmbeddingRemoteStatus {
            host: host.to_owned(),
            spec_id: Some(spec_id),
            consented: grant.is_some(),
            allowed_projects: grant.map_or(0, |g| g.allowed_projects.len()),
            include_events: grant.is_some_and(|g| g.include_events),
            withheld_unapproved: self.last_progress.withheld_unapproved,
            withheld_secret: self.last_progress.withheld_secret,
            requests_sent,
            chars_sent,
        })
    }

    fn status(&self, shared: &Shared, state: EmbeddingState) -> EmbeddingStatus {
        let query_state = shared.current_query_state(&state);
        let remote = self.remote_status(shared);
        match &self.active {
            Some(active) => EmbeddingStatus {
                state,
                model: Some(active.provider.model_name().to_owned()),
                dimensions: Some(active.spec.dimensions),
                vectors_stored: self.last_progress.vectors_stored,
                entities_stored: self.last_progress.entities_stored,
                pending_memories: self.last_progress.pending_memories,
                pending_events: self.last_progress.pending_events,
                skipped_entities: self.last_progress.skipped_entities,
                file_bytes: self.last_progress.file_bytes,
                query_state,
                remote,
                reload_applied: None,
            },
            None => match &self.choice {
                EmbeddingChoice::Off => EmbeddingStatus::off(),
                EmbeddingChoice::Invalid { reason } => EmbeddingStatus::config_invalid(*reason),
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
                    query_state,
                    remote: None,
                    reload_applied: None,
                },
                EmbeddingChoice::OpenAiCompatible(cfg) => EmbeddingStatus {
                    state,
                    model: Some(cfg.model.clone()),
                    dimensions: Some(cfg.dimensions),
                    vectors_stored: self.last_progress.vectors_stored,
                    entities_stored: self.last_progress.entities_stored,
                    pending_memories: self.last_progress.pending_memories,
                    pending_events: self.last_progress.pending_events,
                    skipped_entities: self.last_progress.skipped_entities,
                    file_bytes: self.last_progress.file_bytes,
                    query_state,
                    remote,
                    reload_applied: None,
                },
            },
        }
    }

    fn publish(&self, shared: &Shared, state: EmbeddingState) {
        shared.publish_status(self.status(shared, state));
    }

    fn enter_pause(
        &mut self,
        shared: &Shared,
        reason: &'static str,
        paused_on_generation: Option<u64>,
    ) {
        self.enter_pause_with_min_delay(shared, reason, paused_on_generation, None);
    }

    fn enter_pause_with_min_delay(
        &mut self,
        shared: &Shared,
        reason: &'static str,
        paused_on_generation: Option<u64>,
        min_delay: Option<Duration>,
    ) {
        self.active_run = false;
        self.pause_failures = self.pause_failures.saturating_add(1);
        let delay = retry_delay(
            self.pause_failures,
            shared.cfg.retry_initial,
            shared.cfg.retry_max,
        )
        .max(min_delay.unwrap_or(Duration::ZERO))
        .min(MAX_RETRY_AFTER_CAP);
        let delay_ms = i64::try_from(delay.as_millis()).unwrap_or(i64::MAX);
        let retry_at_ms = shared.cfg.now_ms().saturating_add(delay_ms);
        let retry_at = Instant::now() + delay;
        self.pause_until = Some(retry_at);
        self.paused_on_generation = paused_on_generation;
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
        shared.notify_model_event();
    }

    fn clear_pause(&mut self) {
        self.pause_until = None;
        self.pause_failures = 0;
        self.paused_on_generation = None;
        self.reopened_once = false;
    }

    fn set_off_model_slot(shared: &Shared) {
        *shared
            .model_slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = ModelSlot::Off;
        shared.notify_model_event();
    }

    fn set_awaiting_consent_model_slot(shared: &Shared) {
        *shared
            .model_slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = ModelSlot::AwaitingConsent;
        shared.notify_model_event();
    }

    fn set_configured_model_slot(&self, shared: &Shared, model: Option<SharedModel>) {
        let threshold = self
            .active
            .as_ref()
            .map(|a| a.provider.similarity_threshold())
            .or(match &self.choice {
                EmbeddingChoice::Builtin(b) => Some(b.similarity_threshold),
                EmbeddingChoice::OpenAiCompatible(c) => Some(Some(c.min_similarity)),
                _ => None,
            })
            .flatten();
        *shared
            .model_slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = ModelSlot::Configured { threshold, model };
        shared.notify_model_event();
    }

    /// Detach the current embedder from `model_slot` and retire it without blocking on active
    /// queries (the last finishing query unloads it if any query still holds it).
    fn detach_and_retire_model(&mut self, shared: &Shared, panicked: bool) {
        if self.active.is_some() {
            self.set_configured_model_slot(shared, None);
        } else {
            Self::set_off_model_slot(shared);
        }
        self.retire_active_embedder(shared, panicked);
    }

    /// Take and retire the active embedder instance without waiting for in-flight queries.
    fn retire_active_embedder(&mut self, shared: &Shared, panicked: bool) {
        let Some(instance) = self.active.as_mut().and_then(|a| a.embedder.take()) else {
            return;
        };
        retire_instance(shared, &instance, panicked);
    }

    fn install_shared_model(&self, shared: &Shared, expected_reload_seq: u64) {
        let Some(active) = self.active.as_ref() else {
            Self::set_off_model_slot(shared);
            return;
        };
        if active.provider.is_remote() {
            let grant_rev = active.active_grant.as_ref().map(|g| g.revision);
            let next = active.embedder.as_ref().map(|instance| SharedModel {
                spec_id: active.spec_id.clone(),
                dimensions: active.spec.dimensions,
                threshold: active.provider.similarity_threshold(),
                instance: Arc::clone(instance),
                generation: active.generation,
                config_epoch: self.config_epoch,
            });
            let threshold = active.provider.similarity_threshold();
            {
                // Re-verify monotonic consent/revocation and reload sequence while holding
                // `model_slot` so a concurrent `notify_consent_revoked` or `reload()` can never
                // be overwritten by a stale worker refresh (§4.7).
                let mut slot = shared
                    .model_slot
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let still_valid = grant_rev
                    .is_some_and(|rev| shared.is_consent_valid_for_revision(rev))
                    && shared.reload_requested_seq.load(Ordering::Acquire) == expected_reload_seq;
                *slot = if still_valid {
                    ModelSlot::Configured {
                        threshold,
                        model: next,
                    }
                } else {
                    ModelSlot::AwaitingConsent
                };
            }
            shared.notify_model_event();
            return;
        }
        let next = active.embedder.as_ref().map(|instance| SharedModel {
            spec_id: active.spec_id.clone(),
            dimensions: active.spec.dimensions,
            threshold: active.provider.similarity_threshold(),
            instance: Arc::clone(instance),
            generation: active.generation,
            config_epoch: self.config_epoch,
        });
        self.set_configured_model_slot(shared, next);
    }
}

fn unload_raw_embedder(embedder: &Arc<dyn Embedder>) -> bool {
    let emb = Arc::clone(embedder);
    let res = catch_unwind(AssertUnwindSafe(move || emb.unload()));
    if res.is_err() {
        warn!(
            code = EMBEDDER_PANICKED,
            "embedder panicked during unload; dropping instance"
        );
        false
    } else {
        true
    }
}

/// Retire a managed embedder instance. Unloads immediately on the worker thread when no query is
/// currently using it; otherwise leaves `unload()` to the last finishing query so shutdown,
/// disable, and model switching never block on slow model loading.
fn retire_instance(shared: &Shared, instance: &ManagedEmbedder, panicked: bool) {
    let should_unload = {
        // Strict lock order: `wake_state` -> `instance.lifecycle`.
        let mut wake = shared
            .wake_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if wake.usage.generation == instance.generation {
            wake.usage.loaded = false;
            wake.usage.used_by_query = false;
            wake.usage.last_used_at = None;
        }
        let mut lc = instance
            .lifecycle
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        lc.retired = true;
        if panicked {
            lc.discarded_on_panic = true;
        }
        let unload = lc.active_queries == 0 && lc.needs_unload && !lc.discarded_on_panic;
        if unload {
            lc.needs_unload = false;
        }
        unload
    };
    if should_unload {
        let _ = instance.runtime.unload();
    }
}

fn handle_discard_generation(shared: &Shared, state: &mut WorkerState) {
    let discard_gen = shared
        .wake_state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .discard_generation;
    let should_discard = state
        .active
        .as_ref()
        .is_some_and(|a| a.embedder.is_some() && a.generation <= discard_gen);
    if !should_discard {
        return;
    }
    let discarded_gen = state.active.as_ref().map(|a| a.generation);
    state.detach_and_retire_model(shared, true);
    // If backfill hit a transient error (e.g. poisoned mutex) on this exact discarded generation
    // microseconds before the query panic arrived, clear that spurious backfill pause.
    if discarded_gen.is_some() && state.paused_on_generation == discarded_gen {
        state.clear_pause();
    }
}

fn take_need_embedder_for_query(shared: &Shared) -> bool {
    let mut wake = shared
        .wake_state
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let needed = wake.need_embedder_for_query;
    wake.need_embedder_for_query = false;
    needed
}

/// Rebuild the active model's embedder without resetting query backoff (`config_epoch` unchanged).
fn rebuild_active_embedder(shared: &Shared, state: &mut WorkerState) -> bool {
    let Some(provider) = state.active.as_ref().map(|a| a.provider.clone()) else {
        return false;
    };
    match provider {
        ActiveProvider::Builtin(builtin) => match build_embedder(shared, builtin) {
            Ok(emb) => {
                let spec = emb.spec().clone();
                let spec_id = spec.id();
                let generation = state.alloc_generation();
                let managed = ManagedEmbedder::new_local(generation, emb);
                shared.reset_usage(generation);
                if let Some(active) = state.active.as_mut() {
                    active.spec = spec;
                    active.spec_id = spec_id;
                    active.embedder = Some(managed);
                    active.generation = generation;
                }
                state.install_shared_model(shared, state.applied_reload_seq);
                true
            }
            Err(reason) => {
                state.set_configured_model_slot(shared, None);
                state.enter_pause(shared, reason, None);
                false
            }
        },
        ActiveProvider::Remote(cfg) => {
            let http = Arc::new(HttpEmbedder::new(cfg, shared.cfg.paths.secrets_dir()));
            let spec = http.spec().clone();
            let spec_id = http.spec_id().to_owned();
            let generation = state.alloc_generation();
            let managed = ManagedEmbedder::new_remote(generation, http);
            shared.reset_usage(generation);
            if let Some(active) = state.active.as_mut() {
                active.spec = spec;
                active.spec_id = spec_id;
                active.embedder = Some(managed);
                active.generation = generation;
            }
            state.install_shared_model(shared, state.applied_reload_seq);
            true
        }
    }
}

#[allow(clippy::too_many_lines)]
fn run_worker(shared: &Shared) {
    let mut state = WorkerState::new();
    apply_config(shared, &mut state, false, 0);

    loop {
        if shared.is_closing() {
            break;
        }

        if let Some(pending_reload) = take_pending_reload(shared, state.applied_reload_seq) {
            apply_config(shared, &mut state, true, pending_reload);
            state.applied_reload_seq = pending_reload;
            shared
                .reload_applied_seq
                .store(pending_reload, Ordering::Release);
            let _ = shared.reload_applied_tx.send(pending_reload);
            continue;
        }

        if let Some(pending_consent) = take_pending_consent(shared, state.applied_consent_seq) {
            state.applied_consent_seq = pending_consent;
            state.clear_pause();
            let _ = state.advance_config_epoch(shared);
            let applied_reload = state.applied_reload_seq;
            if ensure_truth_ro(shared, &mut state) {
                refresh_remote_consent(shared, &mut state, applied_reload);
            }
            shared
                .consent_applied_seq
                .store(pending_consent, Ordering::Release);
            let _ = shared.consent_applied_tx.send(pending_consent);
            continue;
        }

        if let Some(reason) = shared.writer.halted_reason() {
            state.detach_and_retire_model(shared, false);
            state.publish(
                shared,
                EmbeddingState::Paused {
                    reason: reason.to_owned(),
                    retry_at_ms: None,
                },
            );
            shared.notify_model_event();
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

        handle_discard_generation(shared, &mut state);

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
            state.paused_on_generation = None;
            state.reopened_once = false;
        }

        // Rebuild on demand for a query resuming after a panic discard even when backfill is idle.
        if take_need_embedder_for_query(shared)
            && state.active.as_ref().is_some_and(|a| a.embedder.is_none())
            && !rebuild_active_embedder(shared, &mut state)
        {
            continue;
        }

        if !ensure_truth_ro(shared, &mut state) {
            continue;
        }

        // For online providers, verify active consent in `store.db` before touching the vector
        // store or sending any network traffic (§4.7).
        let applied_reload = state.applied_reload_seq;
        if state
            .active
            .as_ref()
            .is_some_and(|a| a.provider.is_remote())
            && !refresh_remote_consent(shared, &mut state, applied_reload)
        {
            state.active_run = false;
            state.publish(shared, EmbeddingState::AwaitingConsent);
            if wait_for_event(shared, &mut state, None) {
                break;
            }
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
            state.paused_on_generation = None;
            state.reopened_once = false;
            prune_other_stores_if_needed(shared, &mut state);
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
        state.publish(shared, EmbeddingState::Computing);

        let rest = run_one_batch(shared, &mut state);
        if let Some(rest_dur) = rest
            && !rest_dur.is_zero()
            && rest_between_batches(
                shared,
                state.applied_reload_seq,
                state.applied_consent_seq,
                state.active.as_ref().map(|a| a.generation),
                rest_dur,
            )
        {
            break;
        }
    }

    // Clean shutdown: detach shared model, retire embedder (without blocking on active queries),
    // and close vector DB under `vectors_lock`.
    shared.configured.store(false, Ordering::Release);
    shared.is_remote.store(false, Ordering::Release);
    WorkerState::set_off_model_slot(shared);
    state.retire_active_embedder(shared, false);
    close_vector_slot(shared);
}

fn take_pending_reload(shared: &Shared, applied_seq: u64) -> Option<u64> {
    let wake = shared
        .wake_state
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    (wake.reload_seq != applied_seq).then_some(wake.reload_seq)
}

fn take_pending_consent(shared: &Shared, applied_seq: u64) -> Option<u64> {
    let wake = shared
        .wake_state
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    (wake.consent_seq != applied_seq).then_some(wake.consent_seq)
}

/// Refresh active remote consent from `truth_ro` and synchronize `model_slot` (§4.7).
/// Returns `true` when valid consent matching `active.spec_id` is currently active.
///
/// Updates `consent_revision` monotonically via `fetch_max` and refuses to install any grant whose
/// revision has already been superseded or revoked, so a snapshot read before a revocation can
/// never overwrite the revocation state.
fn refresh_remote_consent(
    shared: &Shared,
    state: &mut WorkerState,
    expected_reload_seq: u64,
) -> bool {
    let Some(spec_id) = state
        .active
        .as_ref()
        .filter(|a| a.provider.is_remote())
        .map(|a| a.spec_id.clone())
    else {
        return false;
    };
    let grant = state
        .truth_ro
        .as_ref()
        .and_then(|truth| EgressGrant::load_from_truth(truth, &spec_id));

    #[cfg(test)]
    {
        let hook = shared
            .test_hooks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .after_refresh_read
            .take();
        if let Some(h) = hook {
            let _ = h.entered.send(());
            let _ = h.release.recv_timeout(Duration::from_secs(10));
        }
    }

    let valid_grant = match grant {
        Some(g) => {
            let prev = shared
                .consent_revision
                .fetch_max(g.revision, Ordering::AcqRel);
            let latest = prev.max(g.revision);
            let revoked = shared.revoked_revision.load(Ordering::Acquire);
            if g.revision < latest || g.revision <= revoked {
                None
            } else {
                Some(g)
            }
        }
        None => None,
    };

    let has_grant = valid_grant.is_some();
    if let Some(active) = state.active.as_mut() {
        active.active_grant = valid_grant;
    }
    if has_grant {
        state.install_shared_model(shared, expected_reload_seq);
    } else {
        WorkerState::set_awaiting_consent_model_slot(shared);
    }
    has_grant
}

fn wait_for_event(shared: &Shared, state: &mut WorkerState, deadline: Option<Instant>) -> bool {
    let active_generation = state
        .active
        .as_ref()
        .and_then(|a| a.embedder.as_ref().map(|_| a.generation));
    let can_rebuild_for_query = state.active.as_ref().is_some_and(|a| a.embedder.is_none())
        && state.pause_until.is_none()
        && shared.writer.halted_reason().is_none();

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
        if wake.consent_seq != state.applied_consent_seq {
            return false;
        }
        if active_generation.is_some_and(|gen_id| wake.discard_generation >= gen_id) {
            return false;
        }
        if wake.need_embedder_for_query && can_rebuild_for_query {
            return false;
        }
        if !can_rebuild_for_query {
            wake.need_embedder_for_query = false;
        }
        if wake.usage.changed {
            wake.usage.changed = false;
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

/// Rest between batches while remaining immediately interruptible by shutdown, reload, consent
/// change, or panic discard.
fn rest_between_batches(
    shared: &Shared,
    applied_reload: u64,
    applied_consent: u64,
    active_generation: Option<u64>,
    duration: Duration,
) -> bool {
    let until = Instant::now() + duration;
    let mut wake = shared
        .wake_state
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    loop {
        if wake.closing {
            return true;
        }
        if wake.reload_seq != applied_reload || wake.consent_seq != applied_consent {
            return false;
        }
        if active_generation.is_some_and(|gen_id| wake.discard_generation >= gen_id) {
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

/// Let a query finish with the model before backfill touches it. Waiting inside the model itself
/// could not be interrupted, so one slow query would hold up shutdown and model switching.
///
/// Returns `false` when a shutdown, reload, or panic discard came first.
fn wait_for_query(shared: &Shared, applied_reload: u64, generation: u64) -> bool {
    let mut wake = shared
        .wake_state
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    loop {
        if wake.closing
            || wake.reload_seq != applied_reload
            || wake.discard_generation >= generation
        {
            return false;
        }
        if wake.usage.generation != generation || wake.usage.active_queries == 0 {
            return true;
        }
        wake = shared
            .wake_cv
            .wait(wake)
            .unwrap_or_else(PoisonError::into_inner);
    }
}

fn compute_next_deadline(
    shared: &Shared,
    state: &WorkerState,
    primary: Option<Instant>,
) -> Option<Instant> {
    let unload_at = state.active.as_ref().and_then(|active| {
        // A query that outlives its retired instance still marks the generation as loaded. There
        // is nothing for the worker to unload then, and an expired deadline would make it spin.
        active.embedder.as_ref()?;
        let wake = shared
            .wake_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let usage = &wake.usage;
        if usage.generation != active.generation || !usage.loaded || usage.active_queries > 0 {
            return None;
        }
        let idle_dur = if usage.used_by_query {
            shared.cfg.query_idle_unload
        } else {
            shared.cfg.idle_unload
        };
        usage.last_used_at.map(|since| since + idle_dur)
    });
    match (primary, unload_at) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn maybe_unload_idle(shared: &Shared, state: &mut WorkerState) {
    let Some(active) = state.active.as_mut() else {
        return;
    };
    let Some(instance) = active.embedder.as_ref().map(Arc::clone) else {
        return;
    };
    let should_unload = {
        // Strict lock order: `wake_state` -> `instance.lifecycle`.
        let mut wake = shared
            .wake_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut lc = instance
            .lifecycle
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let usage = &mut wake.usage;
        if usage.generation != active.generation
            || !usage.loaded
            || usage.active_queries > 0
            || lc.active_queries > 0
            || lc.retired
            || lc.discarded_on_panic
            || !lc.needs_unload
        {
            false
        } else {
            let idle_dur = if usage.used_by_query {
                shared.cfg.query_idle_unload
            } else {
                shared.cfg.idle_unload
            };
            if usage.last_used_at.is_some_and(|t| t.elapsed() >= idle_dur) {
                usage.loaded = false;
                usage.used_by_query = false;
                usage.last_used_at = None;
                lc.needs_unload = false;
                true
            } else {
                false
            }
        }
    };
    if should_unload && !instance.runtime.unload() {
        active.embedder = None;
        state.set_configured_model_slot(shared, None);
        retire_instance(shared, &instance, true);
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
fn apply_config(
    shared: &Shared,
    state: &mut WorkerState,
    is_reload: bool,
    expected_reload_seq: u64,
) {
    let choice = read_embedding_config(&shared.cfg.paths);
    let _ = state.advance_config_epoch(shared);
    state.choice = choice.clone();
    state.clear_pause();
    state.active_run = false;

    match choice {
        EmbeddingChoice::Off => {
            shared.configured.store(false, Ordering::Release);
            shared.is_remote.store(false, Ordering::Release);
            *shared
                .remote_spec_id
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = None;
            WorkerState::set_off_model_slot(shared);
            state.retire_active_embedder(shared, false);
            close_vector_slot(shared);
            state.active = None;
            state.last_progress = VectorProgress::default();
            state.publish(shared, EmbeddingState::Off);
        }
        EmbeddingChoice::Invalid { reason } => {
            shared.configured.store(false, Ordering::Release);
            shared.is_remote.store(false, Ordering::Release);
            *shared
                .remote_spec_id
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = None;
            WorkerState::set_off_model_slot(shared);
            state.retire_active_embedder(shared, false);
            close_vector_slot(shared);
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
            shared.is_remote.store(false, Ordering::Release);
            *shared
                .remote_spec_id
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = None;
            state.requeue_withheld_on_next_sync = false;

            let target = ActiveProvider::Builtin(model);
            let same_model = state
                .active
                .as_ref()
                .is_some_and(|cur| cur.provider.same_target(&target));

            if same_model {
                shared.configured.store(true, Ordering::Release);
                handle_discard_generation(shared, state);
                let need_rebuild = state.active.as_ref().is_some_and(|a| a.embedder.is_none());
                if need_rebuild {
                    state.detach_and_retire_model(shared, false);
                    if !rebuild_active_embedder(shared, state) {
                        return;
                    }
                } else {
                    // Refresh `SharedModel` with the new `config_epoch` after reload.
                    state.install_shared_model(shared, expected_reload_seq);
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
            } else {
                WorkerState::set_off_model_slot(shared);
                state.retire_active_embedder(shared, false);
                close_vector_slot(shared);
                state.last_progress = VectorProgress::default();
                shared.configured.store(true, Ordering::Release);
                let embedder = match build_embedder(shared, model) {
                    Ok(emb) => emb,
                    Err(reason) => {
                        state.active = None;
                        state.enter_pause(shared, reason, None);
                        return;
                    }
                };
                let spec = embedder.spec().clone();
                let spec_id = spec.id();
                let generation = state.alloc_generation();
                let managed = ManagedEmbedder::new_local(generation, embedder);
                shared.reset_usage(generation);
                state.active = Some(ActiveModel {
                    provider: target,
                    spec,
                    spec_id,
                    embedder: Some(managed),
                    generation,
                    other_stores_pruned: false,
                    active_grant: None,
                });
                state.install_shared_model(shared, expected_reload_seq);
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
        EmbeddingChoice::OpenAiCompatible(cfg) => {
            let spec = cfg.spec();
            let spec_id = spec.id();
            let target = ActiveProvider::Remote(cfg.clone());
            let same_spec = state
                .active
                .as_ref()
                .is_some_and(|cur| cur.provider.is_remote() && cur.spec_id == spec_id);
            let same_target = state
                .active
                .as_ref()
                .is_some_and(|cur| cur.provider.same_target(&target));

            if !same_spec {
                close_vector_slot(shared);
                state.last_progress = VectorProgress::default();
            }

            if !same_target {
                WorkerState::set_awaiting_consent_model_slot(shared);
                state.retire_active_embedder(shared, false);
                let http = Arc::new(HttpEmbedder::new(cfg, shared.cfg.paths.secrets_dir()));
                let generation = state.alloc_generation();
                let managed = ManagedEmbedder::new_remote(generation, http);
                shared.reset_usage(generation);
                state.active = Some(ActiveModel {
                    provider: target,
                    spec,
                    spec_id: spec_id.clone(),
                    embedder: Some(managed),
                    generation,
                    other_stores_pruned: false,
                    active_grant: None,
                });
            }

            *shared
                .remote_spec_id
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(spec_id);
            shared.is_remote.store(true, Ordering::Release);
            shared.configured.store(true, Ordering::Release);

            if is_reload {
                state.requeue_withheld_on_next_sync = true;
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

            if ensure_truth_ro(shared, state)
                && refresh_remote_consent(shared, state, expected_reload_seq)
            {
                state.publish(shared, EmbeddingState::Waiting);
            } else {
                WorkerState::set_awaiting_consent_model_slot(shared);
                state.publish(shared, EmbeddingState::AwaitingConsent);
            }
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
                state.enter_pause(shared, "store_corrupt", None);
            } else {
                state.enter_pause(shared, store_error_code(&err), None);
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
    let expected_consent_revision = active.active_grant.as_ref().map(|g| g.revision);
    let should_requeue_withheld =
        active.provider.is_remote() && state.requeue_withheld_on_next_sync;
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
            store.catch_up_with_revision(truth, now_ms, expected_consent_revision)?;
            if should_requeue_withheld {
                store.requeue_withheld(truth, now_ms)?;
            }
            store.progress()
        })
    };

    match op_res {
        Ok(progress) => {
            state.requeue_withheld_on_next_sync = false;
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
        state.enter_pause(shared, "store_corrupt", None);
        return;
    }
    if !state.reopened_once {
        // Close and let the next iteration reopen the vector store once before pausing (§4.5).
        state.reopened_once = true;
        close_vector_slot(shared);
        return;
    }
    close_vector_slot(shared);
    state.enter_pause(shared, "vector_store_error", None);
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
    handle_discard_generation(shared, state);
    if state.active.as_ref()?.embedder.is_none() && !rebuild_active_embedder(shared, state) {
        return None;
    }
    let is_remote = state.active.as_ref()?.provider.is_remote();
    if is_remote {
        return run_remote_batch(shared, state);
    }
    let (instance, local_embedder, dimensions, generation) = {
        let active = state.active.as_ref()?;
        let inst = Arc::clone(active.embedder.as_ref()?);
        let emb = Arc::clone(inst.runtime.local()?);
        (inst, emb, active.spec.dimensions, active.generation)
    };
    let truth = state.truth_ro.as_ref()?;
    let batch_started = Instant::now();

    // 1. Fetch pending texts under `vectors_lock` (handling `resync_required` transparently).
    let entities = match fetch_pending_batch(shared, truth, shared.cfg.max_batch_chars(), None) {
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
            if !wait_for_query(shared, state.applied_reload_seq, generation) {
                return None;
            }
            shared.mark_backfill_used(&instance);
            let split_res = split_checked(&local_embedder, trimmed);
            let parts = match split_res {
                Ok(parts) => parts,
                Err(EmbedCallError::EntityFailed) => {
                    entity_failed = true;
                    break;
                }
                Err(EmbedCallError::GlobalPause(reason)) => {
                    if shared.is_generation_discarded(generation) {
                        state.detach_and_retire_model(shared, true);
                        return None;
                    }
                    state.enter_pause(shared, reason, Some(generation));
                    return None;
                }
                Err(EmbedCallError::Panicked) => {
                    state.detach_and_retire_model(shared, true);
                    state.enter_pause(shared, EMBEDDER_PANICKED, None);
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
        if rest_between_batches(
            shared,
            state.applied_reload_seq,
            state.applied_consent_seq,
            Some(generation),
            last_group_elapsed / 2,
        ) || shared.is_closing_or_reloading(state.applied_reload_seq)
        {
            return None;
        }
        if !wait_for_query(shared, state.applied_reload_seq, generation) {
            return None;
        }
        let (group, rest) = remaining.split_at(group_len(remaining, shared.cfg.max_batch_chars()));
        remaining = rest;
        shared.mark_backfill_used(&instance);
        let started = Instant::now();
        let computed = embed_group(
            shared,
            state.applied_reload_seq,
            &local_embedder,
            group,
            dimensions,
        );
        last_group_elapsed = started.elapsed();
        shared.mark_backfill_used(&instance);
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
                if reason == EMBEDDER_PANICKED {
                    state.detach_and_retire_model(shared, true);
                    state.enter_pause(shared, reason, None);
                } else if shared.is_generation_discarded(generation) {
                    state.detach_and_retire_model(shared, true);
                } else {
                    state.enter_pause(shared, reason, Some(generation));
                }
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
    let commit_res = commit_batch(shared, truth, ready_entities, &failed_list, &[], &[], None);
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

/// Remote HTTP backfill batch (§4.7):
/// - Filters every pending entity through `siltbed-store::egress` before splitting/sending,
///   moving disallowed/secret entities out of `pending` and into `withheld` (deleting any old
///   vectors for them).
/// - Reuses cached vectors for identical text hashes without making HTTP requests.
/// - Splits remaining segments into requests of at most 32 segments and ~8000 chars, resting
///   `remote_rest` (200 ms) between requests (interruptible by shutdown, reload, or consent change).
/// - Re-verifies consent revision, live entity eligibility, unchanged text hash, and latest-rule
///   redaction via `authorize_document_group` before EVERY HTTP request.
#[allow(clippy::too_many_lines)]
fn run_remote_batch(shared: &Shared, state: &mut WorkerState) -> Option<Duration> {
    let (http, spec_id, generation, consent_revision) = {
        let active = state.active.as_ref()?;
        let inst = active.embedder.as_ref()?;
        let http = Arc::clone(inst.runtime.remote()?);
        let grant = active.active_grant.as_ref()?;
        (
            http,
            active.spec_id.clone(),
            active.generation,
            grant.revision,
        )
    };
    let truth = state.truth_ro.as_ref()?;
    let batch_started = Instant::now();

    // 1. Fetch pending texts under `vectors_lock`.
    let entities = match fetch_pending_batch(
        shared,
        truth,
        REMOTE_MAX_CHARS_PER_REQUEST,
        Some(consent_revision),
    ) {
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

    // 2. Check live egress eligibility per entity, separate withheld/empty/allowed, split allowed.
    let mut prepared: Vec<PreparedEntity> = Vec::with_capacity(entities.len());
    let mut withheld_entities: Vec<(VectorEntity, WithholdReason)> = Vec::new();
    let mut failed_entities: BTreeSet<VectorEntity> = BTreeSet::new();
    let mut unique_texts: HashMap<[u8; 32], String> = HashMap::new();
    let mut text_owners: HashMap<[u8; 32], Vec<(VectorEntity, [u8; 32])>> = HashMap::new();
    let mut unique_order: Vec<[u8; 32]> = Vec::new();

    for item in entities {
        if shared.is_closing_or_interrupted(state.applied_reload_seq, state.applied_consent_seq) {
            return None;
        }
        let allowed =
            match check_entity_egress_in_truth(truth, &spec_id, consent_revision, &item.entity) {
                Ok(EgressDecision::Allow(et)) => {
                    if et.texts_hash != item.texts_hash {
                        // Entity changed since `pending_texts`; leave pending for next round.
                        continue;
                    }
                    et
                }
                Ok(EgressDecision::Empty) => {
                    prepared.push(PreparedEntity {
                        entity: item.entity,
                        texts_hash: item.texts_hash,
                        parts: Vec::new(),
                    });
                    continue;
                }
                Ok(EgressDecision::Withhold(reason)) => {
                    withheld_entities.push((item.entity, reason));
                    continue;
                }
                Err(EgressGroupAbort::NoConsent | EgressGroupAbort::RevisionChanged { .. }) => {
                    return None;
                }
            };

        let mut candidate_parts: Vec<(PreparedPart, String)> = Vec::new();
        let mut entity_failed = false;
        let mut entity_secret = false;

        'chunks: for chunk in &allowed.chunks {
            let trimmed = chunk.text.trim();
            if trimmed.is_empty() {
                continue;
            }
            let parts = match http.split(trimmed) {
                Ok(parts) => parts,
                Err(EmbedError::InputTooLong) => {
                    entity_failed = true;
                    break;
                }
                Err(err) => {
                    state.enter_pause(shared, err.code(), Some(generation));
                    return None;
                }
            };

            for (part_no, raw_part) in parts.into_iter().enumerate() {
                let text = raw_part.trim();
                if text.is_empty() {
                    continue;
                }
                // Check EVERY final segment against latest-rule redaction before queuing ANY
                // segment of this entity for HTTP egress (§4.7).
                if !is_egress_text_secret_free(truth, text) {
                    entity_secret = true;
                    break 'chunks;
                }
                let text_hash = sha256(text.as_bytes());
                candidate_parts.push((
                    PreparedPart {
                        version_id: chunk.version_id.clone(),
                        chunk_no: chunk.chunk_no,
                        part_no,
                        text_hash,
                    },
                    text.to_owned(),
                ));
            }
        }

        if entity_secret {
            withheld_entities.push((item.entity, WithholdReason::Secret));
        } else if entity_failed {
            failed_entities.insert(item.entity);
        } else {
            let mut entity_parts = Vec::with_capacity(candidate_parts.len());
            for (part, text) in candidate_parts {
                let text_hash = part.text_hash;
                if let Entry::Vacant(entry) = unique_texts.entry(text_hash) {
                    entry.insert(text);
                    unique_order.push(text_hash);
                }
                text_owners
                    .entry(text_hash)
                    .or_default()
                    .push((item.entity.clone(), item.texts_hash));
                entity_parts.push(part);
            }
            prepared.push(PreparedEntity {
                entity: item.entity,
                texts_hash: item.texts_hash,
                parts: entity_parts,
            });
        }
    }

    // Flush withheld entities immediately so they drop out of `pending` and lose stale vectors
    // even if a later HTTP request fails or gets interrupted.
    if !withheld_entities.is_empty() {
        match mark_withheld_batch(shared, truth, &withheld_entities) {
            Ok(Some(progress)) => state.last_progress = progress,
            Ok(None) => return None,
            Err(err) => {
                handle_store_error(shared, state, &err, "mark_withheld");
                return None;
            }
        }
        withheld_entities.clear();
    }

    // 3. Reuse already-computed vectors for identical text hashes (zero HTTP traffic).
    let mut cached_vectors: HashMap<[u8; 32], Vec<f32>> = HashMap::new();
    if !unique_order.is_empty() {
        match lookup_existing_vectors(shared, &unique_order) {
            Ok(Some(found)) => cached_vectors = found,
            Ok(None) => return None,
            Err(err) => {
                handle_store_error(shared, state, &err, "vector_of_text");
                return None;
            }
        }
    }

    // 4. Send remaining uncached segments in bounded HTTP requests, re-authorizing BEFORE EACH.
    let to_compute: Vec<DocumentGroupItem> = unique_order
        .into_iter()
        .filter(|h| !cached_vectors.contains_key(h))
        .filter_map(|h| {
            let text = unique_texts.remove(&h)?;
            let owners = text_owners.remove(&h).unwrap_or_default();
            Some(DocumentGroupItem {
                text_hash: h,
                text,
                owners,
            })
        })
        .collect();

    let mut rejected_hashes: BTreeSet<[u8; 32]> = BTreeSet::new();
    let mut skipped_entities: BTreeSet<VectorEntity> = BTreeSet::new();
    let mut stale_entities: BTreeSet<VectorEntity> = BTreeSet::new();
    let mut made_http_request = false;
    let mut remaining = to_compute.as_slice();

    while !remaining.is_empty() {
        if made_http_request
            && !shared.cfg.remote_rest.is_zero()
            && rest_between_batches(
                shared,
                state.applied_reload_seq,
                state.applied_consent_seq,
                Some(generation),
                shared.cfg.remote_rest,
            )
        {
            return None;
        }
        if shared.is_closing_or_interrupted(state.applied_reload_seq, state.applied_consent_seq) {
            return None;
        }

        let take = group_len_remote(
            remaining,
            REMOTE_MAX_SEGMENTS_PER_REQUEST,
            REMOTE_MAX_CHARS_PER_REQUEST,
        );
        let (group, rest) = remaining.split_at(take);
        remaining = rest;

        let auth = match authorize_document_group(truth, &spec_id, consent_revision, group) {
            Ok(auth) => auth,
            Err(EgressGroupAbort::NoConsent | EgressGroupAbort::RevisionChanged { .. }) => {
                return None;
            }
        };
        withheld_entities.extend(auth.newly_withheld);
        stale_entities.extend(auth.stale_entities);

        let Some(verified) = auth.verified else {
            continue;
        };

        if shared.is_closing_or_interrupted(state.applied_reload_seq, state.applied_consent_seq)
            || !shared.is_consent_valid_for_revision(consent_revision)
        {
            return None;
        }

        made_http_request = true;
        let deadline = Instant::now() + shared.cfg.batch_deadline;
        match http.embed_with_meter(&verified, deadline, || {
            shared.remote_counters.record_sent(verified.total_chars());
        }) {
            Ok(vectors) => {
                for (hash, vec) in auth.approved_hashes.into_iter().zip(vectors) {
                    cached_vectors.insert(hash, vec);
                }
            }
            Err(HttpEmbedError::Rejected) => {
                if auth.approved_hashes.len() <= 1 {
                    if !withheld_entities.is_empty() {
                        let _ = mark_withheld_batch(shared, truth, &withheld_entities);
                    }
                    // A single-entity batch rejected with 4xx records one failure before pausing
                    // so 3 rejections skip it instead of wedging the backfill queue (§4.7).
                    let single_owners = collect_group_approved_owners(
                        group,
                        &auth.approved_hashes,
                        &withheld_entities,
                        &stale_entities,
                    );
                    if single_owners.len() == 1
                        && let Ok(Some(progress)) = mark_failed_batch(shared, &single_owners)
                    {
                        state.last_progress = progress;
                    }
                    state.enter_pause(shared, "http_rejected", Some(generation));
                    return None;
                }
                // 4xx `http_rejected`: retry items one by one; only pause globally if all fail (§4.7).
                let mut any_succeeded = false;
                let mut attempted = 0usize;
                let mut rejected = 0usize;
                let mut attempted_hashes: Vec<[u8; 32]> = Vec::new();
                for single in group {
                    if shared.is_closing_or_interrupted(
                        state.applied_reload_seq,
                        state.applied_consent_seq,
                    ) || !shared.is_consent_valid_for_revision(consent_revision)
                    {
                        return None;
                    }
                    let single_auth = match authorize_document_group(
                        truth,
                        &spec_id,
                        consent_revision,
                        std::slice::from_ref(single),
                    ) {
                        Ok(a) => a,
                        Err(
                            EgressGroupAbort::NoConsent | EgressGroupAbort::RevisionChanged { .. },
                        ) => return None,
                    };
                    withheld_entities.extend(single_auth.newly_withheld);
                    stale_entities.extend(single_auth.stale_entities);
                    let Some(single_verified) = single_auth.verified else {
                        continue;
                    };
                    if shared.is_closing_or_interrupted(
                        state.applied_reload_seq,
                        state.applied_consent_seq,
                    ) || !shared.is_consent_valid_for_revision(consent_revision)
                    {
                        return None;
                    }
                    attempted += 1;
                    attempted_hashes.push(single.text_hash);
                    let single_deadline = Instant::now() + shared.cfg.batch_deadline;
                    match http.embed_with_meter(&single_verified, single_deadline, || {
                        shared
                            .remote_counters
                            .record_sent(single_verified.total_chars());
                    }) {
                        Ok(mut vecs) => {
                            if let Some(v) = vecs.pop() {
                                cached_vectors.insert(single.text_hash, v);
                                any_succeeded = true;
                            }
                        }
                        Err(HttpEmbedError::Rejected) => {
                            rejected += 1;
                            rejected_hashes.insert(single.text_hash);
                        }
                        Err(HttpEmbedError::RateLimited { retry_after }) => {
                            if !withheld_entities.is_empty() {
                                let _ = mark_withheld_batch(shared, truth, &withheld_entities);
                            }
                            state.enter_pause_with_min_delay(
                                shared,
                                "http_rate_limited",
                                Some(generation),
                                retry_after,
                            );
                            return None;
                        }
                        Err(err) => {
                            if !withheld_entities.is_empty() {
                                let _ = mark_withheld_batch(shared, truth, &withheld_entities);
                            }
                            state.enter_pause(shared, err.code(), Some(generation));
                            return None;
                        }
                    }
                }
                if attempted > 0 && !any_succeeded && rejected == attempted {
                    if !withheld_entities.is_empty() {
                        let _ = mark_withheld_batch(shared, truth, &withheld_entities);
                    }
                    // If every rejected segment belonged to the same single entity, count one
                    // failure so it skips after 3 attempts; when multiple entities all fail,
                    // pause only without marking failures (likely misconfiguration, §4.7).
                    let attempted_owners = collect_group_approved_owners(
                        group,
                        &attempted_hashes,
                        &withheld_entities,
                        &stale_entities,
                    );
                    if attempted_owners.len() == 1
                        && let Ok(Some(progress)) = mark_failed_batch(shared, &attempted_owners)
                    {
                        state.last_progress = progress;
                    }
                    state.enter_pause(shared, "http_rejected", Some(generation));
                    return None;
                }
            }
            Err(HttpEmbedError::RateLimited { retry_after }) => {
                if !withheld_entities.is_empty() {
                    let _ = mark_withheld_batch(shared, truth, &withheld_entities);
                }
                state.enter_pause_with_min_delay(
                    shared,
                    "http_rate_limited",
                    Some(generation),
                    retry_after,
                );
                return None;
            }
            Err(err) => {
                if !withheld_entities.is_empty() {
                    let _ = mark_withheld_batch(shared, truth, &withheld_entities);
                }
                state.enter_pause(shared, err.code(), Some(generation));
                return None;
            }
        }
    }

    // 5. Assemble ready entities, excluding any that became withheld or stale mid-batch.
    let withheld_set: HashSet<VectorEntity> =
        withheld_entities.iter().map(|(e, _)| e.clone()).collect();
    let mut ready_entities: Vec<EntityVectors> = Vec::with_capacity(prepared.len());
    for item in prepared {
        if withheld_set.contains(&item.entity) || stale_entities.contains(&item.entity) {
            continue;
        }
        let mut parts_out = Vec::with_capacity(item.parts.len());
        let mut rejected_by_provider = false;
        let mut missing_vec = false;
        for part in item.parts {
            if rejected_hashes.contains(&part.text_hash) {
                rejected_by_provider = true;
                break;
            }
            let Some(vec) = cached_vectors.get(&part.text_hash) else {
                missing_vec = true;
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
        if rejected_by_provider {
            skipped_entities.insert(item.entity);
        } else if missing_vec {
            failed_entities.insert(item.entity);
        } else {
            ready_entities.push(EntityVectors {
                entity: item.entity,
                texts_hash: item.texts_hash,
                parts: parts_out,
            });
        }
    }

    // 6. Commit vectors, newly-withheld entities, skipped entities, and failures under `vectors_lock`.
    let failed_list: Vec<VectorEntity> = failed_entities.into_iter().collect();
    let skipped_list: Vec<VectorEntity> = skipped_entities.into_iter().collect();
    let commit_res = commit_batch(
        shared,
        truth,
        ready_entities,
        &failed_list,
        &skipped_list,
        &withheld_entities,
        Some(consent_revision),
    );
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
                "remote embedding batch completed"
            );
            state.publish(shared, EmbeddingState::Computing);
            made_http_request.then_some(shared.cfg.remote_rest)
        }
        Ok(None) => None,
        Err(err) => {
            handle_store_error(shared, state, &err, "commit");
            None
        }
    }
}

/// How many remote segments to pack into one HTTP request: at least 1, at most `max_segments`
/// and about `max_chars` characters (§4.7).
fn group_len_remote(items: &[DocumentGroupItem], max_segments: usize, max_chars: usize) -> usize {
    let mut chars = 0usize;
    let fitting = items
        .iter()
        .take(max_segments)
        .take_while(|item| {
            chars = chars.saturating_add(item.text.chars().count());
            chars <= max_chars
        })
        .count();
    fitting.max(1)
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
        match embed_checked(embedder, EmbedKind::Document, texts, dimensions, deadline) {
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
    max_chars: usize,
    consent_revision: Option<i64>,
) -> Result<Option<Vec<EntityTexts>>, StoreError> {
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
                store.catch_up_with_revision(truth, shared.cfg.now_ms(), consent_revision)?;
            }
            Err(err) => return Err(err),
        }
    }
    Ok(Some(Vec::new()))
}

fn collect_group_approved_owners(
    group: &[DocumentGroupItem],
    approved_hashes: &[[u8; 32]],
    withheld: &[(VectorEntity, WithholdReason)],
    stale: &BTreeSet<VectorEntity>,
) -> Vec<VectorEntity> {
    let approved_set: HashSet<[u8; 32]> = approved_hashes.iter().copied().collect();
    let withheld_set: HashSet<&VectorEntity> = withheld.iter().map(|(e, _)| e).collect();
    let mut owners = BTreeSet::new();
    for item in group {
        if !approved_set.contains(&item.text_hash) {
            continue;
        }
        for (owner, _) in &item.owners {
            if !withheld_set.contains(owner) && !stale.contains(owner) {
                owners.insert(owner.clone());
            }
        }
    }
    owners.into_iter().collect()
}

fn mark_failed_batch(
    shared: &Shared,
    failed: &[VectorEntity],
) -> Result<Option<VectorProgress>, StoreError> {
    let mut slot = shared
        .vectors
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let Some(store) = slot.as_mut() else {
        return Ok(None);
    };
    store.mark_failed(failed)?;
    store.progress().map(Some)
}

fn mark_withheld_batch(
    shared: &Shared,
    truth: &TruthStore,
    withheld: &[(VectorEntity, WithholdReason)],
) -> Result<Option<VectorProgress>, StoreError> {
    let mut slot = shared
        .vectors
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let Some(store) = slot.as_mut() else {
        return Ok(None);
    };
    store.mark_withheld(truth, withheld)?;
    store.progress().map(Some)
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
    skipped: &[VectorEntity],
    withheld: &[(VectorEntity, WithholdReason)],
    consent_revision: Option<i64>,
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
                store.catch_up_with_revision(truth, shared.cfg.now_ms(), consent_revision)?;
                store.commit(truth, ready)?
            }
            Err(err) => return Err(err),
        }
    };

    if !withheld.is_empty() {
        store.mark_withheld(truth, withheld)?;
    }
    if !skipped.is_empty() {
        store.mark_skipped(skipped)?;
    }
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

enum QueryEmbedError {
    Timeout,
    Failed(&'static str),
    Panicked,
}

fn embed_checked(
    embedder: &Arc<dyn Embedder>,
    kind: EmbedKind,
    texts: &[&str],
    dimensions: usize,
    deadline: Instant,
) -> Result<Vec<Vec<f32>>, EmbedCallError> {
    let emb = Arc::clone(embedder);
    let res = catch_unwind(AssertUnwindSafe(move || emb.embed(kind, texts, deadline)));
    match res {
        Ok(Ok(vectors)) => check_and_normalize(vectors, texts.len(), dimensions)
            .map_err(|_| EmbedCallError::EntityFailed),
        Ok(Err(EmbedError::InputTooLong)) => Err(EmbedCallError::EntityFailed),
        Ok(Err(err)) => Err(EmbedCallError::GlobalPause(err.code())),
        Err(_) => Err(EmbedCallError::Panicked),
    }
}

fn embed_query_checked(
    embedder: &Arc<dyn Embedder>,
    texts: &[&str],
    dimensions: usize,
    deadline: Instant,
) -> Result<Vec<Vec<f32>>, QueryEmbedError> {
    match embed_checked(embedder, EmbedKind::Query, texts, dimensions, deadline) {
        Ok(vectors) => Ok(vectors),
        Err(EmbedCallError::GlobalPause("deadline_exceeded")) => Err(QueryEmbedError::Timeout),
        Err(EmbedCallError::GlobalPause(reason)) => Err(QueryEmbedError::Failed(reason)),
        Err(EmbedCallError::EntityFailed) => Err(QueryEmbedError::Failed("invalid_model_output")),
        Err(EmbedCallError::Panicked) => Err(QueryEmbedError::Panicked),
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
    if let Some(ref mut remote) = status.remote {
        remote.withheld_unapproved = progress.withheld_unapproved;
        remote.withheld_secret = progress.withheld_secret;
    }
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

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use siltbed_core::embedding::Pooling;
    use siltbed_store::TruthStore;

    use super::*;
    use crate::writer;

    struct CountingEmbedder {
        spec: EmbedSpec,
        query_calls: Arc<AtomicUsize>,
    }

    impl Embedder for CountingEmbedder {
        fn spec(&self) -> &EmbedSpec {
            &self.spec
        }

        fn split<'a>(&self, text: &'a str) -> Result<Vec<&'a str>, EmbedError> {
            Ok(vec![text])
        }

        fn embed(
            &self,
            kind: EmbedKind,
            texts: &[&str],
            _deadline: Instant,
        ) -> Result<Vec<Vec<f32>>, EmbedError> {
            if kind == EmbedKind::Query {
                self.query_calls.fetch_add(1, Ordering::SeqCst);
            }
            Ok(texts
                .iter()
                .map(|_| vec![1.0_f32; self.spec.dimensions])
                .collect())
        }
    }

    #[tokio::test]
    async fn uncalibrated_model_reports_uncalibrated_and_skips_query_embed() {
        let dir = tempfile::Builder::new()
            .prefix("sbvu")
            .tempdir_in("/tmp")
            .unwrap();
        let paths = SiltbedPaths::from_root(dir.path().join("s"));
        let truth = TruthStore::open_or_init(&paths).unwrap();
        let identity = truth.identity().unwrap();
        let (writer, writer_thread) = writer::spawn(truth).unwrap();
        let cfg = DaemonConfig::new(paths);
        let worker_cfg = VectorWorkerConfig::from_daemon(&cfg, identity);

        let spec = EmbedSpec {
            provider: "builtin".into(),
            model: "uncalibrated-test".into(),
            revision: "rev1".into(),
            dimensions: 4,
            max_tokens: 64,
            query_prefix: String::new(),
            document_prefix: String::new(),
            pooling: Pooling::Mean,
        };
        let query_calls = Arc::new(AtomicUsize::new(0));
        let embedder: Arc<dyn Embedder> = Arc::new(CountingEmbedder {
            spec: spec.clone(),
            query_calls: Arc::clone(&query_calls),
        });

        let (status_tx, _) = watch::channel(EmbeddingStatus {
            state: EmbeddingState::Idle,
            model: Some("uncalibrated-test".into()),
            dimensions: Some(4),
            vectors_stored: 0,
            entities_stored: 0,
            pending_memories: 0,
            pending_events: 0,
            skipped_entities: 0,
            file_bytes: 0,
            query_state: None,
            remote: None,
            reload_applied: None,
        });
        let (reload_applied_tx, _) = watch::channel(0u64);
        let (consent_applied_tx, _) = watch::channel(0u64);
        let (model_event_tx, _) = watch::channel(0u64);

        let shared = Arc::new(Shared {
            cfg: worker_cfg,
            writer,
            configured: AtomicBool::new(true),
            is_remote: AtomicBool::new(false),
            remote_spec_id: Mutex::new(None),
            consent_revision: AtomicI64::new(-1),
            revoked_revision: AtomicI64::new(-1),
            reload_requested_seq: AtomicU64::new(0),
            reload_applied_seq: AtomicU64::new(0),
            consent_requested_seq: AtomicU64::new(0),
            consent_applied_seq: AtomicU64::new(0),
            remote_counters: RemoteCounters::default(),
            model_slot: Mutex::new(ModelSlot::Configured {
                threshold: None,
                model: Some(SharedModel {
                    spec_id: spec.id(),
                    dimensions: 4,
                    threshold: None,
                    instance: ManagedEmbedder::new_local(1, embedder),
                    generation: 1,
                    config_epoch: 1,
                }),
            }),
            model_event_tx,
            query_health: Mutex::new(QueryHealth {
                config_epoch: 1,
                ..QueryHealth::default()
            }),
            query_embed_sem: Arc::new(Semaphore::new(1)),
            vectors: Mutex::new(None),
            wake_state: Mutex::new(WakeState::default()),
            wake_cv: Condvar::new(),
            status_tx,
            reload_applied_tx,
            consent_applied_tx,
            test_hooks: Mutex::new(VectorTestHooks::default()),
        });

        let handle = VectorHandle { shared };
        assert_eq!(
            handle.status().query_state,
            Some(EmbeddingQueryState::Uncalibrated)
        );
        let prepared = handle.prepare_semantic_recall(&["wal".to_string()]).await;
        assert!(matches!(prepared, PreparedSemantic::Fallback));
        assert_eq!(query_calls.load(Ordering::SeqCst), 0);

        writer_thread.shut_down();
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn prepare_semantic_recall_times_out_waiting_for_vectors_lock_and_holds_permit() {
        let dir = tempfile::Builder::new()
            .prefix("sbvl")
            .tempdir_in("/tmp")
            .unwrap();
        let paths = SiltbedPaths::from_root(dir.path().join("s"));
        let truth = TruthStore::open_or_init(&paths).unwrap();
        let identity = truth.identity().unwrap();
        let (writer, writer_thread) = writer::spawn(truth).unwrap();
        let cfg =
            DaemonConfig::new(paths.clone()).with_vector_query_timeout(Duration::from_millis(120));
        let worker_cfg = VectorWorkerConfig::from_daemon(&cfg, identity.clone());

        let spec = EmbedSpec {
            provider: "builtin".into(),
            model: "lock-timeout-test".into(),
            revision: "rev1".into(),
            dimensions: 4,
            max_tokens: 64,
            query_prefix: String::new(),
            document_prefix: String::new(),
            pooling: Pooling::Mean,
        };
        let vs = VectorStore::open(&paths, &identity, &spec.id(), 4).unwrap();
        let query_calls = Arc::new(AtomicUsize::new(0));
        let embedder: Arc<dyn Embedder> = Arc::new(CountingEmbedder {
            spec: spec.clone(),
            query_calls: Arc::clone(&query_calls),
        });

        let (status_tx, _) = watch::channel(EmbeddingStatus {
            state: EmbeddingState::Idle,
            model: Some("lock-timeout-test".into()),
            dimensions: Some(4),
            vectors_stored: 0,
            entities_stored: 0,
            pending_memories: 0,
            pending_events: 0,
            skipped_entities: 0,
            file_bytes: 0,
            query_state: Some(EmbeddingQueryState::Ready),
            remote: None,
            reload_applied: None,
        });
        let (reload_applied_tx, _) = watch::channel(0u64);
        let (consent_applied_tx, _) = watch::channel(0u64);
        let (model_event_tx, _) = watch::channel(0u64);

        let shared = Arc::new(Shared {
            cfg: worker_cfg,
            writer,
            configured: AtomicBool::new(true),
            is_remote: AtomicBool::new(false),
            remote_spec_id: Mutex::new(None),
            consent_revision: AtomicI64::new(-1),
            revoked_revision: AtomicI64::new(-1),
            reload_requested_seq: AtomicU64::new(0),
            reload_applied_seq: AtomicU64::new(0),
            consent_requested_seq: AtomicU64::new(0),
            consent_applied_seq: AtomicU64::new(0),
            remote_counters: RemoteCounters::default(),
            model_slot: Mutex::new(ModelSlot::Configured {
                threshold: Some(0.5),
                model: Some(SharedModel {
                    spec_id: spec.id(),
                    dimensions: 4,
                    threshold: Some(0.5),
                    instance: ManagedEmbedder::new_local(1, embedder),
                    generation: 1,
                    config_epoch: 1,
                }),
            }),
            model_event_tx,
            query_health: Mutex::new(QueryHealth {
                config_epoch: 1,
                ..QueryHealth::default()
            }),
            query_embed_sem: Arc::new(Semaphore::new(1)),
            vectors: Mutex::new(Some(vs)),
            wake_state: Mutex::new(WakeState::default()),
            wake_cv: Condvar::new(),
            status_tx,
            reload_applied_tx,
            consent_applied_tx,
            test_hooks: Mutex::new(VectorTestHooks::default()),
        });

        // Hold `vectors_lock` on a dedicated OS thread until explicitly released.
        let (locked_tx, locked_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let shared_for_holder = Arc::clone(&shared);
        let holder = thread::spawn(move || {
            let _guard = shared_for_holder.vectors.lock().unwrap();
            let _ = locked_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(10));
        });
        locked_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        let handle = VectorHandle {
            shared: Arc::clone(&shared),
        };

        // Query 1 must time out within the shared query deadline while waiting on `vectors_lock`.
        let q1_res = tokio::time::timeout(
            Duration::from_millis(800),
            handle.prepare_semantic_recall(&["wal".to_string()]),
        )
        .await;
        assert!(
            matches!(q1_res, Ok(PreparedSemantic::Fallback)),
            "query 1 should fall back within query_timeout while vectors_lock is held"
        );
        assert_eq!(query_calls.load(Ordering::SeqCst), 1);

        // Query 2 arrives while Query 1 is still blocked on `vectors_lock`: the permit must still
        // be held by Query 1 so Query 2 does NOT start a second embed/scan task.
        let q2_res = tokio::time::timeout(
            Duration::from_millis(800),
            handle.prepare_semantic_recall(&["wal".to_string()]),
        )
        .await;
        assert!(
            matches!(q2_res, Ok(PreparedSemantic::Fallback)),
            "query 2 should time out waiting on permit"
        );
        assert_eq!(
            query_calls.load(Ordering::SeqCst),
            1,
            "permit must stay held until the scan task finishes"
        );

        let _ = release_tx.send(());
        holder.join().unwrap();

        // Once Query 1 finishes and releases the permit, Query 3 succeeds.
        let permit = tokio::time::timeout(
            Duration::from_secs(2),
            Arc::clone(&shared.query_embed_sem).acquire_owned(),
        )
        .await
        .expect("permit released after lock holder exited")
        .unwrap();
        drop(permit);

        let q3_res = handle.prepare_semantic_recall(&["wal".to_string()]).await;
        assert!(matches!(q3_res, PreparedSemantic::Ready { .. }));

        writer_thread.shut_down();
    }

    fn spawn_counting_http_server() -> (
        String,
        Arc<AtomicUsize>,
        Arc<AtomicBool>,
        std::net::SocketAddr,
        thread::JoinHandle<()>,
    ) {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let conns = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let conns_c = Arc::clone(&conns);
        let stop_c = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            while !stop_c.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        if stop_c.load(Ordering::Acquire) {
                            break;
                        }
                        conns_c.fetch_add(1, Ordering::SeqCst);
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0u8; 4096];
                        let _ = stream.read(&mut buf);
                        let body = r#"{"data":[{"index":0,"embedding":[1.0,0.0,0.0,0.0]}]}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        (format!("http://{addr}/v1"), conns, stop, addr, handle)
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn remote_query_reauthorizes_after_queueing_before_http_send() {
        let dir = tempfile::Builder::new()
            .prefix("sbvq5")
            .tempdir_in("/tmp")
            .unwrap();
        let paths = SiltbedPaths::from_root(dir.path().join("s"));
        let (base_url, conns, stop, addr, srv) = spawn_counting_http_server();

        let mut truth = TruthStore::open_or_init(&paths).unwrap();
        let identity = truth.identity().unwrap();
        let siltbed_store::EnsureProjectOutcome::Resolved(proj) = truth
            .ensure_project(
                &siltbed_store::ProjectIdentity {
                    cwd: Some("/work/item5".into()),
                    ..siltbed_store::ProjectIdentity::default()
                },
                1_000,
            )
            .unwrap()
        else {
            panic!("expected project");
        };
        let pid = proj.project_id;

        let toml = format!(
            "version = 1\n[retrieval]\nembedding = \"r\"\n[embedding.r]\nkind = \"openai-compatible\"\nbase_url = \"{base_url}\"\nmodel = \"m5\"\ndimensions = 4\nmin_similarity = 0.5\n"
        );
        let cfg_parsed = match config::parse(&toml) {
            EmbeddingChoice::OpenAiCompatible(c) => c,
            other => panic!("unexpected: {other:?}"),
        };
        let spec_id = cfg_parsed.spec().id();
        let consent = truth
            .set_embedding_consent(
                &siltbed_core::api::human::HumanEmbeddingConsentSetRequest {
                    spec_id: spec_id.clone(),
                    endpoint: base_url,
                    model: "m5".into(),
                    project_ids: vec![pid.clone()],
                    include_events: false,
                    expected_revision: None,
                },
                2_000,
            )
            .unwrap();

        let (writer, writer_thread) = crate::writer::spawn(truth).unwrap();
        let readers = ReaderPool::new(paths.clone(), identity.clone());
        let vs = VectorStore::open(&paths, &identity, &spec_id, 4).unwrap();
        let daemon_cfg =
            DaemonConfig::new(paths.clone()).with_vector_query_timeout(Duration::from_secs(5));
        let worker_cfg = VectorWorkerConfig::from_daemon(&daemon_cfg, identity);

        let http = Arc::new(HttpEmbedder::new(cfg_parsed, paths.secrets_dir()));
        let managed = ManagedEmbedder::new_remote(1, http);
        let (status_tx, _) = watch::channel(EmbeddingStatus::off());
        let (reload_applied_tx, _) = watch::channel(0u64);
        let (consent_applied_tx, _) = watch::channel(0u64);
        let (model_event_tx, _) = watch::channel(0u64);

        let shared = Arc::new(Shared {
            cfg: worker_cfg,
            writer,
            configured: AtomicBool::new(true),
            is_remote: AtomicBool::new(true),
            remote_spec_id: Mutex::new(Some(spec_id.clone())),
            consent_revision: AtomicI64::new(consent.revision),
            revoked_revision: AtomicI64::new(-1),
            reload_requested_seq: AtomicU64::new(0),
            reload_applied_seq: AtomicU64::new(0),
            consent_requested_seq: AtomicU64::new(0),
            consent_applied_seq: AtomicU64::new(0),
            remote_counters: RemoteCounters::default(),
            model_slot: Mutex::new(ModelSlot::Configured {
                threshold: Some(0.5),
                model: Some(SharedModel {
                    spec_id: spec_id.clone(),
                    dimensions: 4,
                    threshold: Some(0.5),
                    instance: managed,
                    generation: 1,
                    config_epoch: 1,
                }),
            }),
            model_event_tx,
            query_health: Mutex::new(QueryHealth {
                config_epoch: 1,
                ..QueryHealth::default()
            }),
            query_embed_sem: Arc::new(Semaphore::new(1)),
            vectors: Mutex::new(Some(vs)),
            wake_state: Mutex::new(WakeState::default()),
            wake_cv: Condvar::new(),
            status_tx,
            reload_applied_tx,
            consent_applied_tx,
            test_hooks: Mutex::new(VectorTestHooks::default()),
        });
        let handle = VectorHandle {
            shared: Arc::clone(&shared),
        };
        let check = QueryProjectCheck::Human {
            filter: siltbed_core::recall::RecallProjectFilter::All,
            caller: Some(siltbed_store::ProjectIdentity {
                cwd: Some("/work/item5".into()),
                ..siltbed_store::ProjectIdentity::default()
            }),
        };

        // 1. Baseline: proves the query path connects when project stays allowed!
        let ok_res = handle
            .prepare_remote_semantic_recall(&readers, check.clone(), &["sqlite".into()])
            .await;
        assert!(matches!(ok_res, PreparedSemantic::Ready { .. }));
        assert_eq!(conns.load(Ordering::SeqCst), 1);

        // 2. Arm pause AFTER early-exit check, BEFORE semaphore acquire.
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        shared.test_hooks.lock().unwrap().before_remote_sem_acquire = Some(AsyncPauseHook {
            entered: entered_tx,
            release: release_rx,
        });

        let handle_q = handle.clone();
        let readers_q = readers.clone();
        let query_task = tokio::spawn(async move {
            handle_q
                .prepare_remote_semantic_recall(&readers_q, check, &["after-queue-flip".into()])
                .await
        });

        // Wait deterministically for the query to pass early authorization and pause before queue.
        tokio::time::timeout(Duration::from_secs(5), entered_rx)
            .await
            .unwrap()
            .unwrap();

        // While queued, flip `no_egress = 1` on the project directly in `store.db`!
        let pid_str = pid.as_str().to_owned();
        let db_path = paths.store_db();
        let out = std::process::Command::new("sqlite3")
            .arg(&db_path)
            .arg(format!(
                "UPDATE projects SET no_egress = 1 WHERE id = '{pid_str}';"
            ))
            .output()
            .unwrap();
        assert!(out.status.success());

        // Release query -> post-queue live re-check MUST reject with ZERO new HTTP connections!
        let _ = release_tx.send(());
        let res = query_task.await.unwrap();
        assert!(
            matches!(res, PreparedSemantic::Fallback),
            "query whose project flipped no_egress while queued must fall back"
        );
        assert_eq!(
            conns.load(Ordering::SeqCst),
            1,
            "must make zero new HTTP connections when permission changed during queueing"
        );

        stop.store(true, Ordering::Release);
        let _ = std::net::TcpStream::connect(addr);
        let _ = srv.join();
        writer_thread.shut_down();
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn stale_refresh_remote_consent_cannot_overwrite_concurrent_revocation() {
        let dir = tempfile::Builder::new()
            .prefix("sbv10")
            .tempdir_in("/tmp")
            .unwrap();
        let paths = SiltbedPaths::from_root(dir.path().join("s"));
        let (base_url, conns, stop, addr, srv) = spawn_counting_http_server();

        let mut truth = TruthStore::open_or_init(&paths).unwrap();
        let identity = truth.identity().unwrap();
        let siltbed_store::EnsureProjectOutcome::Resolved(proj) = truth
            .ensure_project(
                &siltbed_store::ProjectIdentity {
                    cwd: Some("/work/item10".into()),
                    ..siltbed_store::ProjectIdentity::default()
                },
                1_000,
            )
            .unwrap()
        else {
            panic!("expected project");
        };

        let toml = format!(
            "version = 1\n[retrieval]\nembedding = \"r\"\n[embedding.r]\nkind = \"openai-compatible\"\nbase_url = \"{base_url}\"\nmodel = \"m10\"\ndimensions = 4\nmin_similarity = 0.5\n"
        );
        let cfg_parsed = match config::parse(&toml) {
            EmbeddingChoice::OpenAiCompatible(c) => c,
            other => panic!("unexpected: {other:?}"),
        };
        let spec_id = cfg_parsed.spec().id();
        let consent = truth
            .set_embedding_consent(
                &siltbed_core::api::human::HumanEmbeddingConsentSetRequest {
                    spec_id: spec_id.clone(),
                    endpoint: base_url,
                    model: "m10".into(),
                    project_ids: vec![proj.project_id],
                    include_events: false,
                    expected_revision: None,
                },
                2_000,
            )
            .unwrap();
        assert_eq!(consent.revision, 1);

        let truth_ro = TruthStore::open_read_only(&paths.store_db()).unwrap();
        let (writer, writer_thread) = crate::writer::spawn(truth).unwrap();
        let daemon_cfg = DaemonConfig::new(paths.clone());
        let worker_cfg = VectorWorkerConfig::from_daemon(&daemon_cfg, identity);

        let http = Arc::new(HttpEmbedder::new(cfg_parsed.clone(), paths.secrets_dir()));
        let managed = ManagedEmbedder::new_remote(1, http);
        let (status_tx, _) = watch::channel(EmbeddingStatus::off());
        let (reload_applied_tx, _) = watch::channel(0u64);
        let (consent_applied_tx, _) = watch::channel(0u64);
        let (model_event_tx, _) = watch::channel(0u64);

        let shared = Arc::new(Shared {
            cfg: worker_cfg,
            writer,
            configured: AtomicBool::new(true),
            is_remote: AtomicBool::new(true),
            remote_spec_id: Mutex::new(Some(spec_id.clone())),
            consent_revision: AtomicI64::new(-1),
            revoked_revision: AtomicI64::new(-1),
            reload_requested_seq: AtomicU64::new(0),
            reload_applied_seq: AtomicU64::new(0),
            consent_requested_seq: AtomicU64::new(0),
            consent_applied_seq: AtomicU64::new(0),
            remote_counters: RemoteCounters::default(),
            model_slot: Mutex::new(ModelSlot::AwaitingConsent),
            model_event_tx,
            query_health: Mutex::new(QueryHealth::default()),
            query_embed_sem: Arc::new(Semaphore::new(1)),
            vectors: Mutex::new(None),
            wake_state: Mutex::new(WakeState::default()),
            wake_cv: Condvar::new(),
            status_tx,
            reload_applied_tx,
            consent_applied_tx,
            test_hooks: Mutex::new(VectorTestHooks::default()),
        });
        let handle = VectorHandle {
            shared: Arc::clone(&shared),
        };

        let mut wstate = WorkerState::new();
        wstate.truth_ro = Some(truth_ro);
        wstate.active = Some(ActiveModel {
            provider: ActiveProvider::Remote(cfg_parsed.clone()),
            spec: cfg_parsed.spec(),
            spec_id,
            embedder: Some(managed),
            generation: 1,
            other_stores_pruned: false,
            active_grant: None,
        });

        // Arm hook right after `refresh_remote_consent` reads rev=1 from `truth_ro`.
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        shared.test_hooks.lock().unwrap().after_refresh_read = Some(SyncPauseHook {
            entered: entered_tx,
            release: release_rx,
        });

        let shared_for_refresh = Arc::clone(&shared);
        let refresh_thread = thread::spawn(move || {
            let ok = refresh_remote_consent(&shared_for_refresh, &mut wstate, 0);
            (
                ok,
                wstate.active.as_ref().and_then(|a| a.active_grant.clone()),
            )
        });

        // Wait deterministically until `refresh_remote_consent` has read the old rev=1 grant.
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        // Now revoke at rev=2 while `refresh_remote_consent` is paused!
        handle.notify_consent_revoked(2);
        assert_eq!(shared.consent_revision.load(Ordering::Acquire), 2);
        assert_eq!(shared.revoked_revision.load(Ordering::Acquire), 2);
        assert!(shared.is_consent_currently_revoked());

        // Resume `refresh_remote_consent` with its stale rev=1 snapshot!
        let _ = release_tx.send(());
        let (has_grant, stored_grant) = refresh_thread.join().unwrap();

        assert!(
            !has_grant,
            "stale rev=1 refresh must return false after rev=2 revoke"
        );
        assert!(stored_grant.is_none());
        assert_eq!(
            shared.consent_revision.load(Ordering::Acquire),
            2,
            "consent_revision must stay monotonic at 2"
        );
        assert_eq!(shared.revoked_revision.load(Ordering::Acquire), 2);
        assert!(shared.is_consent_currently_revoked());
        assert!(matches!(
            *shared.model_slot.lock().unwrap(),
            ModelSlot::AwaitingConsent
        ));
        assert_eq!(conns.load(Ordering::SeqCst), 0);

        stop.store(true, Ordering::Release);
        let _ = std::net::TcpStream::connect(addr);
        let _ = srv.join();
        writer_thread.shut_down();
    }
}
