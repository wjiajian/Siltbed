//! Dedicated background reflection worker thread (`docs/REFLECT_PLAN.md` §10.4, §10.5).
//!
//! Architecture & invariants:
//! - Wakes on startup, `reflect_reload`, consent changes, collection round end, `reflect_run`,
//!   pause expiry, session quiet-period expiry (2h), and local midnight; sleeps with zero polling
//!   whenever no scheduled work exists.
//! - Zero processes and zero connections when unconfigured, invalid config, unconsented,
//!   mismatched `engine_id`, `human_only`, pending background proposals >= 20, or today >= 20.
//! - Never holds the writer thread, any read-only SQLite connection, or any mutex while waiting
//!   on a model engine.
//! - Re-checks consent revision, `engine_id`, session state, project egress, and access mode
//!   immediately before every chunk; writes once per session only after all chunks succeed.
//! - Cancels in-flight local agent process groups and abandons blocked HTTP calls promptly on
//!   consent change/revoke, reload, hard delete, session undo, `no_egress`/archive, `human_only`,
//!   or shutdown.
//! - Logs and status expose only fixed error codes, counts, source names, and engine names —
//!   never titles, bodies, prompts, quotes, or stderr fragments.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use siltbed_core::api::human::{ReflectSourceStatus, ReflectStatus, ReflectWorkerState};
use siltbed_core::ids::SessionId;
use siltbed_core::model::{AgentAccessMode, SourceProvider};
use siltbed_core::paths::SiltbedPaths;
use siltbed_core::reflect::{
    REFLECT_DAILY_SESSION_LIMIT, REFLECT_MAX_SESSION_FAILURES, REFLECT_PENDING_PROPOSAL_LIMIT,
    ReflectAbortReason, ReflectCandidatesRequest, ReflectConsentState, ReflectEngineKind,
    ReflectMaterialOutcome, ReflectMaterialRequest, ReflectProposalInput, ReflectStatusCounts,
    ReflectStatusCountsRequest, WriteReflectProposalsOutcome, WriteReflectProposalsRequest,
};
use siltbed_reflect::config::{self, ReflectChoice, ReflectEngineConfig, ReflectSelection};
use siltbed_reflect::error::ReflectError;
use siltbed_reflect::parse::parse_and_verify;
use siltbed_reflect::probe::{
    ProgramFingerprint, ReflectVendorHomes, fingerprint_program, run_sample_probe_with_control,
};
use siltbed_reflect::process::cleanup_stale_run_dirs;
use siltbed_reflect::prompt::{build_prompt, reflect_output_schema};
use siltbed_reflect::{ReflectCallControl, ReflectEngine, ReflectRuntimePaths};
use siltbed_store::{StoreError, TruthStore};
use tokio::sync::{Notify, watch};
use tracing::{debug, error, info, warn};

use crate::clock::Clock;
use crate::config::{DaemonConfig, ReflectEngineFactory};
use crate::error::store_error_code;
use crate::readers::ReaderPool;
use crate::writer::{Priority, WriterError, WriterHandle};

const MAX_CONFIG_FILE_BYTES: u64 = 256 * 1024;
const SYNC_WAIT_CAP: Duration = Duration::from_secs(3);
const SHUTDOWN_JOIN_CAP: Duration = Duration::from_secs(5);
const CONSECUTIVE_FAILED_SESSIONS_TO_PAUSE: u32 = 3;

#[derive(Clone)]
struct ReflectWorkerConfig {
    paths: SiltbedPaths,
    reflect_run_dir: String,
    runtime_paths: ReflectRuntimePaths,
    clock: Clock,
    engine_factory: ReflectEngineFactory,
    probe_local_agents: bool,
    quiet_ms: i64,
    retry_initial: Duration,
    retry_max: Duration,
    call_timeout: Duration,
}

impl ReflectWorkerConfig {
    fn from_daemon(config: &DaemonConfig) -> Self {
        let retry_initial = config.reflect_retry_initial;
        let retry_max = config.reflect_retry_max.max(retry_initial);
        let vendor_homes = ReflectVendorHomes {
            claude: config.homes.claude.clone(),
            codex: config.homes.codex.clone(),
        };
        Self {
            paths: config.paths.clone(),
            reflect_run_dir: config
                .paths
                .reflect_run_dir()
                .to_string_lossy()
                .into_owned(),
            runtime_paths: ReflectRuntimePaths::from_siltbed_paths(&config.paths)
                .with_vendor_homes(vendor_homes),
            clock: Arc::clone(&config.clock),
            engine_factory: Arc::clone(&config.reflect_engine_factory),
            probe_local_agents: config.reflect_probe_local_agents,
            quiet_ms: config.reflect_quiet_ms,
            retry_initial,
            retry_max,
            call_timeout: config.reflect_call_timeout,
        }
    }

    fn now_ms(&self) -> i64 {
        (self.clock)()
    }
}

#[derive(Debug, Clone, Default)]
struct EngineHealth {
    consecutive_failed_sessions: u32,
    pause_level: u32,
    pause_reason: Option<String>,
    pause_until_ms: Option<i64>,
    pause_generation: u64,
    sticky_left_behind: bool,
}

impl EngineHealth {
    fn active_pause(&self, now_ms: i64) -> Option<(&str, i64)> {
        let until = self.pause_until_ms?;
        if now_ms < until {
            Some((self.pause_reason.as_deref().unwrap_or("paused"), until))
        } else {
            None
        }
    }

    fn clear_expired(&mut self, now_ms: i64) {
        if let Some(until) = self.pause_until_ms
            && now_ms >= until
        {
            self.pause_until_ms = None;
            self.pause_reason = None;
        }
    }

    fn clear_pause_for_run(&mut self) {
        self.pause_until_ms = None;
        self.pause_reason = None;
        self.sticky_left_behind = false;
    }

    /// Clear transient pause/failure state on a normal session commit, NEVER clearing a
    /// `session_left_behind` pause or any pause recorded after this session started (§10.8).
    fn reset_on_success(&mut self, expected_generation: u64) {
        if self.sticky_left_behind
            || self.pause_generation != expected_generation
            || self.pause_reason.as_deref() == Some("session_left_behind")
        {
            return;
        }
        self.consecutive_failed_sessions = 0;
        self.pause_level = 0;
        self.pause_reason = None;
        self.pause_until_ms = None;
    }

    /// Clear sticky `session_left_behind` state ONLY after a fresh sample dry-run passes without
    /// any newer pause having been recorded (§10.8).
    fn clear_after_probe_success(&mut self, expected_generation: u64) {
        if self.pause_generation != expected_generation {
            return;
        }
        self.sticky_left_behind = false;
        self.consecutive_failed_sessions = 0;
        self.pause_level = 0;
        self.pause_reason = None;
        self.pause_until_ms = None;
    }

    fn record_session_left_behind(
        &mut self,
        now_ms: i64,
        retry_initial: Duration,
        retry_max: Duration,
    ) {
        self.record_pause(
            now_ms,
            "session_left_behind",
            None,
            retry_initial,
            retry_max,
        );
        self.sticky_left_behind = true;
    }

    fn record_pause(
        &mut self,
        now_ms: i64,
        reason: &str,
        retry_after: Option<Duration>,
        retry_initial: Duration,
        retry_max: Duration,
    ) {
        let initial_ms = i64::try_from(retry_initial.as_millis()).unwrap_or(600_000);
        let max_ms = i64::try_from(retry_max.as_millis())
            .unwrap_or(21_600_000)
            .max(initial_ms);
        let shift = self.pause_level.min(10);
        let base_ms = initial_ms.saturating_mul(1_i64 << shift).min(max_ms);
        let dur_ms = match retry_after {
            Some(ra) => {
                let ra_ms = i64::try_from(ra.as_millis()).unwrap_or(max_ms);
                base_ms.max(ra_ms).min(max_ms)
            }
            None => base_ms,
        };
        self.pause_until_ms = Some(now_ms.saturating_add(dur_ms));
        self.pause_reason = Some(reason.to_owned());
        self.pause_level = self.pause_level.saturating_add(1);
        self.pause_generation = self.pause_generation.saturating_add(1);
    }
}

#[derive(Debug, Clone, Default)]
struct SessionDeferral {
    level: u32,
    defer_until_ms: i64,
}

struct StopSignal {
    stopped: AtomicBool,
    notify: Notify,
}

impl StopSignal {
    fn new() -> Self {
        Self {
            stopped: AtomicBool::new(false),
            notify: Notify::new(),
        }
    }

    fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    fn mark_stopped(&self) {
        if !self.stopped.swap(true, Ordering::AcqRel) {
            self.notify.notify_waiters();
        }
    }

    async fn wait_until(&self, deadline: tokio::time::Instant) -> bool {
        if self.is_stopped() {
            return true;
        }
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_stopped() {
                return true;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return self.is_stopped();
            }
        }
    }
}

/// Async waiter for one or more cancelled in-flight reflection calls to stop sending
/// (`docs/REFLECT_PLAN.md` §10.8). Empty when no call was in flight (zero delay).
#[derive(Clone, Default)]
pub struct ReflectStopWait {
    signals: Vec<Arc<StopSignal>>,
}

impl ReflectStopWait {
    fn from_signals(signals: Vec<Arc<StopSignal>>) -> Self {
        Self { signals }
    }

    /// Combine two waiters, deduplicating shared signals.
    #[must_use]
    pub fn merge(mut self, other: Self) -> Self {
        for sig in other.signals {
            if !sig.is_stopped() && !self.signals.iter().any(|s| Arc::ptr_eq(s, &sig)) {
                self.signals.push(sig);
            }
        }
        self
    }

    /// Wait up to [`SYNC_WAIT_CAP`] (3s) for all captured cancelled calls to stop sending.
    /// Returns `true` immediately when empty or once every call has stopped, `false` on timeout.
    pub async fn wait(self) -> bool {
        if self.signals.is_empty() {
            return true;
        }
        let deadline = tokio::time::Instant::now() + SYNC_WAIT_CAP;
        for sig in self.signals {
            if !sig.wait_until(deadline).await {
                return false;
            }
        }
        true
    }
}

struct ActiveCall {
    engine_id: String,
    cancel: Arc<AtomicBool>,
    stopped: Arc<StopSignal>,
}

struct SendGate {
    choice: ReflectChoice,
    pause_count: usize,
    active_call: Option<ActiveCall>,
    /// Currently executing reflection write job on the writer thread (if any).
    /// Only waited on by `reload()` so writer-queued RPCs (revoke/purge/undo/archive)
    /// can never wait on themselves.
    active_write: Option<Arc<StopSignal>>,
    /// Cancelled calls whose `stopped` signal has not yet fired.
    cancelling_calls: Vec<Arc<StopSignal>>,
    /// In-flight reflection writes observed during a config-changing reload that have not yet finished.
    cancelling_writes: Vec<Arc<StopSignal>>,
}

impl SendGate {
    fn new(choice: ReflectChoice) -> Self {
        Self {
            choice,
            pause_count: 0,
            active_call: None,
            active_write: None,
            cancelling_calls: Vec::new(),
            cancelling_writes: Vec::new(),
        }
    }

    fn prune_stopped_cancelling(&mut self) {
        self.cancelling_calls.retain(|s| !s.is_stopped());
        self.cancelling_writes.retain(|s| !s.is_stopped());
    }

    fn push_unique_signal(list: &mut Vec<Arc<StopSignal>>, sig: &Arc<StopSignal>) {
        if !sig.is_stopped() && !list.iter().any(|s| Arc::ptr_eq(s, sig)) {
            list.push(Arc::clone(sig));
        }
    }

    fn cancel_active_locked(&mut self, invalidation_seq: &AtomicU64) -> ReflectStopWait {
        invalidation_seq.fetch_add(1, Ordering::SeqCst);
        self.prune_stopped_cancelling();
        if let Some(ref active) = self.active_call {
            active.cancel.store(true, Ordering::SeqCst);
            let stopped = Arc::clone(&active.stopped);
            Self::push_unique_signal(&mut self.cancelling_calls, &stopped);
        }
        ReflectStopWait::from_signals(self.cancelling_calls.clone())
    }

    fn collect_reload_wait_locked(
        &mut self,
        changed: bool,
        invalidation_seq: &AtomicU64,
    ) -> ReflectStopWait {
        let mut wait = if changed {
            let call_wait = self.cancel_active_locked(invalidation_seq);
            if let Some(ref active_write) = self.active_write {
                let w = Arc::clone(active_write);
                Self::push_unique_signal(&mut self.cancelling_writes, &w);
            }
            call_wait
        } else {
            self.prune_stopped_cancelling();
            ReflectStopWait::from_signals(self.cancelling_calls.clone())
        };
        if !self.cancelling_writes.is_empty() {
            wait = wait.merge(ReflectStopWait::from_signals(
                self.cancelling_writes.clone(),
            ));
        }
        wait
    }
}

/// Counted guard that prevents the reflect worker from starting any new model call while a
/// mutating operation (revoke, purge, session undo, switch to `human_only`, or memory archive)
/// is queued or executing on the writer thread.
///
/// Moving this guard into the writer closure guarantees it is released (and wakes the worker)
/// whether the job commits, errors, panics, or is dropped on disconnect/shutdown.
#[must_use = "keep the pause guard alive until the mutating write finishes"]
pub struct ReflectSendPauseGuard {
    shared: Arc<Shared>,
    stop_wait: ReflectStopWait,
}

impl ReflectSendPauseGuard {
    /// Return a waiter for any in-flight reflection call cancelled when this guard was acquired.
    pub fn stop_wait(&self) -> ReflectStopWait {
        self.stop_wait.clone()
    }
}

impl Drop for ReflectSendPauseGuard {
    fn drop(&mut self) {
        let remaining = {
            let mut gate = self.shared.lock_gate();
            gate.pause_count = gate.pause_count.saturating_sub(1);
            gate.pause_count
        };
        if remaining == 0 {
            self.shared.wake(|s| {
                s.dirty = true;
            });
        }
    }
}

struct ActiveCancelGuard<'a> {
    shared: &'a Shared,
    cancel: Arc<AtomicBool>,
    stopped: Arc<StopSignal>,
    control_handed_out: bool,
}

impl<'a> ActiveCancelGuard<'a> {
    /// Atomically verify `pause_count == 0`, `!cancel`, and `invalidation_seq == start_invalidation`,
    /// then register `(engine_id, cancel, stopped)` under `send_gate` so there is zero gap between
    /// checking invalidation/pause and installing `active_call`.
    fn try_register(
        shared: &'a Shared,
        engine_id: &str,
        cancel: &Arc<AtomicBool>,
        start_invalidation: u64,
    ) -> Option<Self> {
        let mut gate = shared.lock_gate();
        if gate.pause_count > 0
            || cancel.load(Ordering::SeqCst)
            || shared.invalidation_seq.load(Ordering::SeqCst) != start_invalidation
        {
            return None;
        }
        let stopped = Arc::new(StopSignal::new());
        gate.active_call = Some(ActiveCall {
            engine_id: engine_id.to_owned(),
            cancel: Arc::clone(cancel),
            stopped: Arc::clone(&stopped),
        });
        Some(Self {
            shared,
            cancel: Arc::clone(cancel),
            stopped,
            control_handed_out: false,
        })
    }

    /// Build [`ReflectCallControl`] wired to this active call's stopped-sending signal.
    fn make_control(
        &mut self,
        cancel: &Arc<AtomicBool>,
        expected_program: Option<ProgramFingerprint>,
        leftover_cancel: Option<&Arc<AtomicBool>>,
    ) -> ReflectCallControl {
        self.control_handed_out = true;
        let stopped = Arc::clone(&self.stopped);
        ReflectCallControl::new(Arc::clone(cancel))
            .with_expected_program(expected_program)
            .with_leftover_cancel(leftover_cancel.cloned())
            .with_on_stopped_sending(move || stopped.mark_stopped())
    }
}

impl Drop for ActiveCancelGuard<'_> {
    fn drop(&mut self) {
        if !self.control_handed_out {
            self.stopped.mark_stopped();
        }
        let still_sending = !self.stopped.is_stopped();
        if still_sending {
            // Outer call returned (e.g., timeout, error, or unwind) before the underlying sending
            // thread finished: cancel it immediately and keep its stop signal tracked until it exits
            // so subsequent revoke/reload/purge waits for it (§10.8).
            self.cancel.store(true, Ordering::SeqCst);
        }
        let mut gate = self.shared.lock_gate();
        if gate
            .active_call
            .as_ref()
            .is_some_and(|a| Arc::ptr_eq(&a.stopped, &self.stopped))
        {
            gate.active_call = None;
        }
        if still_sending {
            SendGate::push_unique_signal(&mut gate.cancelling_calls, &self.stopped);
        }
        gate.prune_stopped_cancelling();
    }
}

enum ReflectWriteResult {
    Cancelled,
    Outcome(WriteReflectProposalsOutcome),
}

struct ActiveWriteGuard<'a> {
    shared: &'a Shared,
    done: Arc<StopSignal>,
}

impl<'a> ActiveWriteGuard<'a> {
    /// Atomically verify under `send_gate` that no invalidation, send pause, cancellation, or
    /// shutdown occurred, and register an in-flight write signal before releasing `send_gate`
    /// (§10.8). Never holds `send_gate` while SQLite executes.
    fn try_begin(shared: &'a Shared, cancel: &AtomicBool, start_invalidation: u64) -> Option<Self> {
        let mut gate = shared.lock_gate();
        if gate.pause_count > 0
            || cancel.load(Ordering::SeqCst)
            || shared.invalidation_seq.load(Ordering::SeqCst) != start_invalidation
            || shared.closing.load(Ordering::SeqCst)
        {
            return None;
        }
        let done = Arc::new(StopSignal::new());
        gate.active_write = Some(Arc::clone(&done));
        Some(Self { shared, done })
    }
}

impl Drop for ActiveWriteGuard<'_> {
    fn drop(&mut self) {
        self.done.mark_stopped();
        let mut gate = self.shared.lock_gate();
        if gate
            .active_write
            .as_ref()
            .is_some_and(|w| Arc::ptr_eq(w, &self.done))
        {
            gate.active_write = None;
        }
        gate.prune_stopped_cancelling();
    }
}

#[derive(Default)]
struct WakeState {
    dirty: bool,
    run_seq: u64,
    closing: bool,
    finished: bool,
}

struct Shared {
    cfg: ReflectWorkerConfig,
    writer: WriterHandle,
    readers: Option<ReaderPool>,
    tokio_handle: Option<tokio::runtime::Handle>,
    reload_lock: tokio::sync::Mutex<()>,
    engine_health: Mutex<HashMap<String, EngineHealth>>,
    verified_programs: Mutex<HashMap<String, ProgramFingerprint>>,
    session_deferrals: Mutex<HashMap<SessionId, SessionDeferral>>,
    send_gate: Mutex<SendGate>,
    closing: Arc<AtomicBool>,
    running: AtomicBool,
    run_requested_seq: AtomicU64,
    invalidation_seq: AtomicU64,
    wake_state: Mutex<WakeState>,
    wake_cv: Condvar,
    finished_cv: Condvar,
    status_tx: watch::Sender<ReflectStatus>,
    run_applied_tx: watch::Sender<u64>,
}

impl Shared {
    fn lock_wake(&self) -> std::sync::MutexGuard<'_, WakeState> {
        self.wake_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_health(&self) -> std::sync::MutexGuard<'_, HashMap<String, EngineHealth>> {
        self.engine_health
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_verified_programs(
        &self,
    ) -> std::sync::MutexGuard<'_, HashMap<String, ProgramFingerprint>> {
        self.verified_programs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn engine_pause_generation(&self, engine_id: &str) -> u64 {
        self.lock_health()
            .get(engine_id)
            .map_or(0, |h| h.pause_generation)
    }

    fn is_engine_paused(&self, engine_id: &str, now_ms: i64) -> bool {
        self.lock_health()
            .get(engine_id)
            .is_some_and(|h| h.active_pause(now_ms).is_some())
    }

    fn is_program_verified(&self, engine_id: &str, fp: ProgramFingerprint) -> bool {
        self.lock_verified_programs()
            .get(engine_id)
            .is_some_and(|&prev| prev == fp)
    }

    fn mark_program_verified(&self, engine_id: &str, fp: ProgramFingerprint) {
        self.lock_verified_programs()
            .insert(engine_id.to_owned(), fp);
    }

    fn invalidate_verified_program(&self, engine_id: &str) {
        self.lock_verified_programs().remove(engine_id);
    }

    fn invalidation_seq(&self) -> u64 {
        self.invalidation_seq.load(Ordering::SeqCst)
    }

    fn pause_session_left_behind(&self, kind: ReflectEngineKind, explicit_engine_id: Option<&str>) {
        let now_ms = self.cfg.now_ms();
        let choice = self.current_choice();
        let mut affected = std::collections::HashSet::new();
        if let Some(eid) = explicit_engine_id {
            affected.insert(eid.to_owned());
        }
        if let ReflectChoice::Enabled(sel) = choice {
            for cfg in sel.sources().values() {
                if cfg.kind() == kind {
                    affected.insert(cfg.engine_id());
                }
            }
        }
        if affected.is_empty() {
            return;
        }
        {
            let mut health_map = self.lock_health();
            let mut verified = self.lock_verified_programs();
            for eid in &affected {
                health_map
                    .entry(eid.clone())
                    .or_default()
                    .record_session_left_behind(now_ms, self.cfg.retry_initial, self.cfg.retry_max);
                verified.remove(eid);
            }
        }
        // Only cancel an in-flight call belonging to one of the affected engines (§10.8).
        self.cancel_active_for_engines(&affected);
        self.wake(|s| {
            s.dirty = true;
        });
    }

    fn lock_deferrals(&self) -> std::sync::MutexGuard<'_, HashMap<SessionId, SessionDeferral>> {
        self.session_deferrals
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_gate(&self) -> std::sync::MutexGuard<'_, SendGate> {
        self.send_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn current_choice(&self) -> ReflectChoice {
        self.lock_gate().choice.clone()
    }

    /// Atomically snapshot `(invalidation_seq, choice)` under `send_gate` so any reload that
    /// replaces `choice` after this snapshot is guaranteed to have incremented `invalidation_seq`.
    fn snapshot_invalidation_and_choice(&self) -> (u64, ReflectChoice) {
        let gate = self.lock_gate();
        (
            self.invalidation_seq.load(Ordering::SeqCst),
            gate.choice.clone(),
        )
    }

    fn is_send_paused(&self) -> bool {
        self.lock_gate().pause_count > 0
    }

    fn cancel_active(&self) -> ReflectStopWait {
        let mut gate = self.lock_gate();
        gate.cancel_active_locked(&self.invalidation_seq)
    }

    fn cancel_active_for_engines(&self, affected: &std::collections::HashSet<String>) {
        let mut gate = self.lock_gate();
        gate.prune_stopped_cancelling();
        let to_track = gate
            .active_call
            .as_ref()
            .filter(|active| affected.contains(&active.engine_id))
            .map(|active| {
                active.cancel.store(true, Ordering::SeqCst);
                Arc::clone(&active.stopped)
            });
        if let Some(stopped) = to_track
            && !stopped.is_stopped()
            && !gate
                .cancelling_calls
                .iter()
                .any(|s| Arc::ptr_eq(s, &stopped))
        {
            gate.cancelling_calls.push(stopped);
        }
    }

    fn defer_session(&self, session_id: &SessionId, now_ms: i64) -> i64 {
        let initial_ms = i64::try_from(self.cfg.retry_initial.as_millis()).unwrap_or(600_000);
        let max_ms = i64::try_from(self.cfg.retry_max.as_millis())
            .unwrap_or(21_600_000)
            .max(initial_ms);
        let mut map = self.lock_deferrals();
        let entry = map.entry(session_id.clone()).or_default();
        let shift = entry.level.min(10);
        let dur_ms = initial_ms.saturating_mul(1_i64 << shift).min(max_ms);
        let until = now_ms.saturating_add(dur_ms);
        entry.defer_until_ms = until;
        entry.level = entry.level.saturating_add(1);
        until
    }

    fn clear_session_deferral(&self, session_id: &SessionId) {
        self.lock_deferrals().remove(session_id);
    }

    fn clear_all_session_deferrals(&self) {
        self.lock_deferrals().clear();
    }

    fn wake(&self, change: impl FnOnce(&mut WakeState)) {
        {
            let mut state = self.lock_wake();
            change(&mut state);
        }
        self.wake_cv.notify_one();
    }

    fn is_closing(&self) -> bool {
        self.lock_wake().closing
    }

    fn publish_status(&self, next: ReflectStatus) {
        let _ = self.status_tx.send_if_modified(|cur| {
            let changed = *cur != next;
            *cur = next;
            changed
        });
    }

    /// Execute a short read-only `TruthStore` query and immediately return/drop the connection.
    fn with_truth_ro<T, F>(&self, f: F) -> Result<T, StoreError>
    where
        T: Send + 'static,
        F: FnOnce(&TruthStore) -> Result<T, StoreError> + Send + 'static,
    {
        if tokio::runtime::Handle::try_current().is_err()
            && let (Some(readers), Some(rt)) = (&self.readers, &self.tokio_handle)
        {
            return match rt.block_on(readers.with_truth(f)) {
                Ok(v) => Ok(v),
                Err(crate::readers::ReadError::Store(err)) => Err(err),
                Err(crate::readers::ReadError::IndexNotReady) => Err(StoreError::CorruptData {
                    context: "reflect.read_index_not_ready",
                }),
                Err(crate::readers::ReadError::TaskFailed) => {
                    Err(StoreError::Io(io::Error::other("reader pool task failed")))
                }
            };
        }
        let store = TruthStore::open_read_only(&self.cfg.paths.store_db())?;
        let res = f(&store);
        drop(store);
        res
    }

    fn build_status_from_store(&self, truth: &TruthStore) -> Result<ReflectStatus, StoreError> {
        let now_ms = self.cfg.now_ms();
        let (day_start_ms, next_midnight_ms) = local_day_bounds_ms(now_ms);
        let choice = self.current_choice();
        let policy = truth.access_policy()?;
        let consent_state = truth.reflect_consent()?;
        let counts = truth.reflect_status_counts(&ReflectStatusCountsRequest {
            now_ms,
            day_start_ms,
            quiet_ms: self.cfg.quiet_ms,
            max_session_failures: REFLECT_MAX_SESSION_FAILURES,
            reflect_run_dir: Some(self.cfg.reflect_run_dir.clone()),
        })?;
        let health = self.lock_health().clone();
        let is_running = self.running.load(Ordering::Acquire);
        Ok(assemble_reflect_status(
            &choice,
            policy.agent_mode,
            &consent_state,
            &counts,
            &health,
            now_ms,
            next_midnight_ms,
            is_running,
        ))
    }
}

/// Handle for interacting with the background reflection worker thread. Cheap to clone.
#[derive(Clone)]
pub struct ReflectHandle {
    shared: Arc<Shared>,
}

/// Owns the background reflection OS thread. Must be shut down BEFORE `WriterThread`.
pub struct ReflectThread {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

/// Spawn the background reflection worker thread (dormant when `[reflect]` is unconfigured or unconsented).
pub(crate) fn spawn(
    config: &DaemonConfig,
    writer: WriterHandle,
    readers: Option<ReaderPool>,
) -> Result<(ReflectHandle, ReflectThread), io::Error> {
    let worker_cfg = ReflectWorkerConfig::from_daemon(config);

    // Startup cleanup of stale `<root>/run/reflect/r-*` directories left by prior crashes (§10.4).
    let (removed, failed) =
        cleanup_stale_run_dirs(worker_cfg.runtime_paths.run_reflect_dir.as_path());
    if removed > 0 || failed > 0 {
        if failed > 0 {
            warn!(
                code = "reflect_run_cleanup_partial",
                removed, failed, "cleaned stale reflect work directories with errors"
            );
        } else {
            info!(removed, "cleaned stale reflect work directories");
        }
    }

    let initial_choice = load_reflect_choice(&worker_cfg.paths);
    let tokio_handle = tokio::runtime::Handle::try_current().ok();
    let (status_tx, _) = watch::channel(ReflectStatus::off(0));
    let (run_applied_tx, _) = watch::channel(0u64);

    let shared = Arc::new(Shared {
        cfg: worker_cfg,
        writer,
        readers,
        tokio_handle,
        reload_lock: tokio::sync::Mutex::new(()),
        engine_health: Mutex::new(HashMap::new()),
        verified_programs: Mutex::new(HashMap::new()),
        session_deferrals: Mutex::new(HashMap::new()),
        send_gate: Mutex::new(SendGate::new(initial_choice)),
        closing: Arc::new(AtomicBool::new(false)),
        running: AtomicBool::new(false),
        run_requested_seq: AtomicU64::new(0),
        invalidation_seq: AtomicU64::new(0),
        wake_state: Mutex::new(WakeState {
            dirty: true,
            ..WakeState::default()
        }),
        wake_cv: Condvar::new(),
        finished_cv: Condvar::new(),
        status_tx,
        run_applied_tx,
    });

    if let Ok(initial_status) = shared.with_truth_ro({
        let s = Arc::clone(&shared);
        move |truth| s.build_status_from_store(truth)
    }) {
        shared.publish_status(initial_status);
    }

    let worker_shared = Arc::clone(&shared);
    let thread = thread::Builder::new()
        .name("reflect".into())
        .spawn(move || run_worker(&worker_shared))?;

    Ok((
        ReflectHandle {
            shared: Arc::clone(&shared),
        },
        ReflectThread {
            shared,
            thread: Some(thread),
        },
    ))
}

impl ReflectHandle {
    /// Latest cached snapshot of reflection status.
    pub fn status(&self) -> ReflectStatus {
        self.shared.status_tx.borrow().clone()
    }

    /// Compute a fresh reflection status snapshot directly from `truth` using the worker's
    /// live config and in-memory engine pause state.
    pub(crate) fn status_from_truth(
        &self,
        truth: &TruthStore,
    ) -> Result<ReflectStatus, StoreError> {
        let status = self.shared.build_status_from_store(truth)?;
        self.shared.publish_status(status.clone());
        Ok(status)
    }

    /// Return the daemon's currently loaded `[reflect]` configuration choice.
    pub(crate) fn current_choice(&self) -> ReflectChoice {
        self.shared.current_choice()
    }

    /// Return `<root>/run/reflect` path string used for candidate/preview filtering.
    pub(crate) fn reflect_run_dir(&self) -> &str {
        &self.shared.cfg.reflect_run_dir
    }

    async fn refresh_and_publish_status(&self) -> Option<ReflectStatus> {
        let refreshed = if let Some(ref readers) = self.shared.readers {
            let s = Arc::clone(&self.shared);
            readers
                .with_truth(move |truth| s.build_status_from_store(truth))
                .await
                .ok()
        } else {
            let s = Arc::clone(&self.shared);
            tokio::task::spawn_blocking(move || {
                s.with_truth_ro({
                    let s2 = Arc::clone(&s);
                    move |truth| s2.build_status_from_store(truth)
                })
                .ok()
            })
            .await
            .ok()
            .flatten()
        };
        if let Some(ref fresh) = refreshed {
            self.shared.publish_status(fresh.clone());
        }
        refreshed
    }

    /// Re-read `config.toml` under an async serialization lock and install the effective
    /// [`ReflectChoice`] immediately (§10.8):
    /// - Same valid config: do not cancel any active call or invalidate its result; clear expired
    ///   pauses, wait up to 3s for any previously cancelled call that has not stopped sending yet,
    ///   refresh status, and wake the worker.
    /// - Changed or invalid config: atomically under `send_gate`, install `next_choice`, bump
    ///   `invalidation_seq`, and cancel any in-flight call; prune stale engine health; wait up to
    ///   3s for all cancelled calls to stop sending; refresh status; and wake the worker.
    pub async fn reload(&self) -> ReflectStatus {
        let _reload_guard = self.shared.reload_lock.lock().await;

        let paths = self.shared.cfg.paths.clone();
        let next_choice = tokio::task::spawn_blocking(move || load_reflect_choice(&paths))
            .await
            .unwrap_or(ReflectChoice::Invalid {
                reason: "config_unreadable",
            });

        let (changed, stop_wait) = {
            let mut gate = self.shared.lock_gate();
            let unchanged =
                !matches!(next_choice, ReflectChoice::Invalid { .. }) && gate.choice == next_choice;
            if !unchanged {
                gate.choice = next_choice.clone();
            }
            let wait = gate.collect_reload_wait_locked(!unchanged, &self.shared.invalidation_seq);
            (!unchanged, wait)
        };

        if changed {
            prune_stale_engine_health(&self.shared, &next_choice);
        } else {
            let now_ms = self.shared.cfg.now_ms();
            let mut health = self.shared.lock_health();
            for entry in health.values_mut() {
                entry.clear_expired(now_ms);
            }
        }

        // Wake before the first await: if the caller disconnects while we wait below, the worker
        // must still pick up the configuration installed above.
        self.shared.wake(|s| {
            s.dirty = true;
        });
        let applied = stop_wait.wait().await;
        let fresh = self.refresh_and_publish_status().await;

        let mut status = fresh.unwrap_or_else(|| self.status());
        status.reload_applied = Some(applied);
        status
    }

    /// Cancel any in-flight reflect run and wake the worker after consent is granted or replaced.
    /// Returns a waiter for any cancelled call to stop sending.
    pub fn notify_consent_updated(&self) -> ReflectStopWait {
        let stop_wait = self.shared.cancel_active();
        self.shared.wake(|s| {
            s.dirty = true;
        });
        stop_wait
    }

    /// Cancel any in-flight reflect run and wake the worker after consent is revoked.
    /// Returns a waiter for any cancelled call to stop sending.
    pub fn notify_consent_revoked(&self) -> ReflectStopWait {
        self.notify_consent_updated()
    }

    /// Acquire a counted guard that blocks the reflect worker from starting any new model call,
    /// and atomically cancels any currently in-flight call under the same lock.
    pub fn pause_sending_and_cancel(&self) -> ReflectSendPauseGuard {
        let stop_wait = {
            let mut gate = self.shared.lock_gate();
            gate.pause_count = gate.pause_count.saturating_add(1);
            gate.cancel_active_locked(&self.shared.invalidation_seq)
        };
        ReflectSendPauseGuard {
            shared: Arc::clone(&self.shared),
            stop_wait,
        }
    }

    /// Immediately cancel any in-flight reflect run (e.g. hard delete, session undo, memory
    /// archive, `no_egress` change, switch to `human_only`) and wake the worker to re-evaluate.
    /// Returns a waiter for any cancelled call to stop sending.
    pub fn cancel_in_flight_and_wake(&self) -> ReflectStopWait {
        let stop_wait = self.shared.cancel_active();
        self.shared.wake(|s| {
            s.dirty = true;
        });
        stop_wait
    }

    /// Wake the worker after a collection round or human review action without cancelling an
    /// active reflect run.
    pub fn wake(&self) {
        self.shared.wake(|s| {
            s.dirty = true;
        });
    }

    /// Pause all currently configured engines matching `kind` with fixed code `session_left_behind`,
    /// invalidate their sample-probe verification, and cancel any in-flight call immediately
    /// (§10.4, §10.5, §10.8). Does not affect other engines.
    pub fn notify_session_left_behind(&self, kind: ReflectEngineKind) {
        self.shared.pause_session_left_behind(kind, None);
    }

    /// Clear in-memory engine pauses and per-session deferrals and trigger an immediate reflection
    /// pass (`POST /v1/human/reflect_run`). Never bypasses daily limit, pending limit,
    /// `human_only`, writer halt, or consent.
    pub async fn run_now(&self) -> (bool, ReflectStatus) {
        {
            let mut health = self.shared.lock_health();
            for entry in health.values_mut() {
                entry.clear_pause_for_run();
            }
        }
        self.shared.clear_all_session_deferrals();
        let target = self
            .shared
            .run_requested_seq
            .fetch_add(1, Ordering::AcqRel)
            .saturating_add(1);
        let mut rx = self.shared.run_applied_tx.subscribe();
        self.shared.wake(|s| {
            s.run_seq = target;
            s.dirty = true;
        });
        let _ = tokio::time::timeout(SYNC_WAIT_CAP, rx.wait_for(|&v| v >= target)).await;
        let status = self.status();
        let accepted = self.shared.writer.halted_reason().is_none()
            && !self.shared.is_send_paused()
            && matches!(
                status.state,
                ReflectWorkerState::Running | ReflectWorkerState::Idle
            );
        (accepted, status)
    }
}

impl ReflectThread {
    /// Cancel any active reflect run and stop the worker thread within [`SHUTDOWN_JOIN_CAP`].
    ///
    /// Local agent subprocess groups are terminated immediately on cancel; blocked HTTP calls run
    /// on an abandonable worker thread (which exits at most at `MAX_RUN_DURATION = 180s` via
    /// `timeout_global` with its result discarded), so `shut_down` never stalls for 180s.
    pub fn shut_down(mut self) {
        self.shared.closing.store(true, Ordering::SeqCst);
        let _ = self.shared.cancel_active();
        self.shared.wake(|s| {
            s.closing = true;
        });
        let deadline = Instant::now() + SHUTDOWN_JOIN_CAP;
        let finished = {
            let mut guard = self.shared.lock_wake();
            while !guard.finished {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                let (next_guard, res) = self
                    .shared
                    .finished_cv
                    .wait_timeout(guard, rem)
                    .unwrap_or_else(PoisonError::into_inner);
                guard = next_guard;
                if res.timed_out() && !guard.finished {
                    break;
                }
            }
            guard.finished
        };
        if finished {
            if let Some(handle) = self.thread.take()
                && handle.join().is_err()
            {
                error!(
                    code = "reflect_thread_panicked",
                    "the reflect thread panicked"
                );
            }
        } else {
            warn!(
                code = "reflect_shutdown_timeout",
                "reflect thread exceeded shutdown wait cap; detaching"
            );
        }
    }
}

impl Drop for ReflectThread {
    fn drop(&mut self) {
        if self.thread.is_some() {
            self.shared.closing.store(true, Ordering::SeqCst);
            let _ = self.shared.cancel_active();
            self.shared.wake(|s| {
                s.closing = true;
            });
        }
    }
}

struct FinishGuard<'a>(&'a Shared);

impl Drop for FinishGuard<'_> {
    fn drop(&mut self) {
        self.0.running.store(false, Ordering::Release);
        {
            let mut state = self.0.lock_wake();
            state.finished = true;
        }
        self.0.finished_cv.notify_all();
    }
}

#[allow(clippy::too_many_lines)]
fn run_worker(shared: &Arc<Shared>) {
    let _finish_guard = FinishGuard(shared);
    let mut applied_run = 0u64;

    loop {
        if shared.is_closing() {
            break;
        }

        // Apply pending `run_now` notifications.
        let want_run = {
            let mut wake = shared.lock_wake();
            if wake.closing {
                break;
            }
            wake.dirty = false;
            wake.run_seq
        };

        if want_run != applied_run {
            applied_run = want_run;
        }

        let step = execute_one_step(shared);

        // Always persist latest applied `run_seq` even when there are currently 0 subscribers
        // (`watch::Sender::send` drops values with no active receiver).
        let _ = shared.run_applied_tx.send_replace(applied_run);

        match step {
            StepOutcome::ProcessedOne => {
                // Immediately loop to check if another eligible session is waiting (subject to
                // daily/pending limits and interruption checks).
            }
            StepOutcome::SleepUntil(next_wake_ms) => {
                wait_for_wakeup(shared, next_wake_ms);
            }
            StepOutcome::Stop => break,
        }
    }
}

enum StepOutcome {
    ProcessedOne,
    SleepUntil(Option<i64>),
    Stop,
}

#[allow(clippy::too_many_lines)]
fn execute_one_step(shared: &Arc<Shared>) -> StepOutcome {
    if shared.is_closing() {
        return StepOutcome::Stop;
    }

    // Record `start_invalidation` and read `choice` together under `send_gate` so any config swap
    // arriving after this point is guaranteed to be observed as an invalidation before any call.
    let (start_invalidation, choice) = shared.snapshot_invalidation_and_choice();
    let now_ms = shared.cfg.now_ms();
    let (day_start_ms, next_midnight_ms) = local_day_bounds_ms(now_ms);

    // Clear any expired pauses before checking eligibility and publishing status.
    {
        let mut health = shared.lock_health();
        for entry in health.values_mut() {
            entry.clear_expired(now_ms);
        }
    }

    // Read snapshot via short-lived read-only connection, returned immediately.
    let quiet_ms = shared.cfg.quiet_ms;
    let reflect_run_dir = shared.cfg.reflect_run_dir.clone();
    let choice_for_read = choice.clone();
    let snapshot = shared.with_truth_ro(move |truth| {
        let policy = truth.access_policy()?;
        let consent_state = truth.reflect_consent()?;
        let counts = truth.reflect_status_counts(&ReflectStatusCountsRequest {
            now_ms,
            day_start_ms,
            quiet_ms,
            max_session_failures: REFLECT_MAX_SESSION_FAILURES,
            reflect_run_dir: Some(reflect_run_dir.clone()),
        })?;
        let candidates = if matches!(choice_for_read, ReflectChoice::Enabled(_))
            && policy.agent_mode != AgentAccessMode::HumanOnly
            && consent_state.active.is_some()
        {
            truth
                .list_reflect_candidates(&ReflectCandidatesRequest {
                    now_ms,
                    quiet_ms,
                    max_session_failures: REFLECT_MAX_SESSION_FAILURES,
                    reflect_run_dir: Some(reflect_run_dir.clone()),
                    limit: None,
                })?
                .candidates
        } else {
            Vec::new()
        };
        let next_quiet_at = if let ReflectChoice::Enabled(ref sel) = choice_for_read
            && policy.agent_mode != AgentAccessMode::HumanOnly
            && consent_state.active.is_some()
        {
            let engine_ids: HashMap<SourceProvider, String> = sel
                .sources()
                .iter()
                .map(|(&p, cfg)| (p, cfg.engine_id()))
                .collect();
            truth.next_quiet_reflect_session_at(
                &ReflectCandidatesRequest {
                    now_ms,
                    quiet_ms,
                    max_session_failures: REFLECT_MAX_SESSION_FAILURES,
                    reflect_run_dir: Some(reflect_run_dir),
                    limit: None,
                },
                &engine_ids,
            )?
        } else {
            None
        };
        Ok((
            policy.agent_mode,
            consent_state,
            counts,
            candidates,
            next_quiet_at,
        ))
    });

    let (agent_mode, consent_state, counts, candidates, next_quiet_at) = match snapshot {
        Ok(v) => v,
        Err(err) => {
            warn!(
                code = store_error_code(&err),
                "reflect worker failed to read truth store"
            );
            return StepOutcome::SleepUntil(None);
        }
    };

    let health_snap = shared.lock_health().clone();
    let status = assemble_reflect_status(
        &choice,
        agent_mode,
        &consent_state,
        &counts,
        &health_snap,
        now_ms,
        next_midnight_ms,
        false,
    );
    shared.publish_status(status);

    // Zero-process, zero-connection gates (§4, §5, §10.5):
    let ReflectChoice::Enabled(ref selection) = choice else {
        return StepOutcome::SleepUntil(None);
    };
    if agent_mode == AgentAccessMode::HumanOnly {
        return StepOutcome::SleepUntil(None);
    }
    let Some(ref active_consent) = consent_state.active else {
        return StepOutcome::SleepUntil(None);
    };
    if shared.writer.halted_reason().is_some() || shared.is_send_paused() {
        return StepOutcome::SleepUntil(None);
    }
    if counts.pending_proposals >= REFLECT_PENDING_PROPOSAL_LIMIT {
        return StepOutcome::SleepUntil(None);
    }
    if counts.reflected_today >= REFLECT_DAILY_SESSION_LIMIT {
        // Wake at local midnight if sessions exist or might become ready.
        let wake_at = if counts.waiting_sessions > 0 || next_quiet_at.is_some() {
            Some(next_midnight_ms)
        } else {
            None
        };
        return StepOutcome::SleepUntil(wake_at);
    }

    // Pick first candidate whose configured engine matches consent's `engine_id`, is not paused,
    // and is not deferred from a prior no-progress attempt.
    let deferrals_snap = shared.lock_deferrals().clone();
    let mut earliest_pause_wake: Option<i64> = None;
    let mut earliest_defer_wake: Option<i64> = None;
    let mut chosen: Option<(siltbed_core::reflect::ReflectCandidate, ReflectEngineConfig)> = None;
    for cand in candidates {
        let Some(cfg) = selection.get(cand.provider) else {
            continue;
        };
        let cfg_eid = cfg.engine_id();
        if cfg_eid != cand.engine_id {
            continue;
        }
        if let Some((_, retry_at)) = health_snap
            .get(&cfg_eid)
            .and_then(|h| h.active_pause(now_ms))
        {
            earliest_pause_wake =
                Some(earliest_pause_wake.map_or(retry_at, |cur| cur.min(retry_at)));
            continue;
        }
        if let Some(def) = deferrals_snap.get(&cand.session_id)
            && now_ms < def.defer_until_ms
        {
            earliest_defer_wake = Some(
                earliest_defer_wake.map_or(def.defer_until_ms, |cur| cur.min(def.defer_until_ms)),
            );
            continue;
        }
        chosen = Some((cand, cfg.clone()));
        break;
    }

    let Some((candidate, engine_cfg)) = chosen else {
        let next_wake = [earliest_pause_wake, earliest_defer_wake, next_quiet_at]
            .into_iter()
            .flatten()
            .min();
        return StepOutcome::SleepUntil(next_wake);
    };

    if shared.is_closing() {
        return StepOutcome::Stop;
    }
    if shared.is_send_paused() || shared.writer.halted_reason().is_some() {
        return StepOutcome::SleepUntil(None);
    }
    if shared.invalidation_seq() != start_invalidation {
        return StepOutcome::ProcessedOne;
    }

    // Load sanitized material (read-only connection borrowed and returned immediately).
    let session_id = candidate.session_id.clone();
    let expected_rev = active_consent.revision;
    let run_dir = shared.cfg.reflect_run_dir.clone();
    let material_outcome = shared.with_truth_ro(move |truth| {
        truth.load_reflect_material(&ReflectMaterialRequest {
            session_id,
            expected_consent_revision: Some(expected_rev),
            now_ms,
            reflect_run_dir: Some(run_dir),
        })
    });

    let material = match material_outcome {
        Ok(ReflectMaterialOutcome::Ready(mat)) => mat,
        Ok(ReflectMaterialOutcome::Aborted(reason)) => {
            debug!(
                code = abort_reason_code(reason),
                provider = candidate.provider.as_str(),
                "reflection material load aborted before engine invocation"
            );
            if shared.is_closing() {
                return StepOutcome::Stop;
            }
            if shared.is_send_paused() {
                return StepOutcome::SleepUntil(None);
            }
            if shared.invalidation_seq() == start_invalidation
                && !is_external_cancellation_abort(reason)
            {
                shared.defer_session(&candidate.session_id, shared.cfg.now_ms());
            }
            return StepOutcome::ProcessedOne;
        }
        Err(err) => {
            warn!(
                code = store_error_code(&err),
                "reflection material load failed"
            );
            shared.defer_session(&candidate.session_id, shared.cfg.now_ms());
            return StepOutcome::ProcessedOne;
        }
    };

    if material.chunks.is_empty() {
        shared.defer_session(&candidate.session_id, shared.cfg.now_ms());
        return StepOutcome::ProcessedOne;
    }

    if shared.is_send_paused() || shared.writer.halted_reason().is_some() {
        return StepOutcome::SleepUntil(None);
    }

    // Mark Running and publish status before invoking the model (still holding ZERO locks / DB connections!).
    shared.running.store(true, Ordering::Release);
    let running_status = assemble_reflect_status(
        &choice,
        agent_mode,
        &consent_state,
        &counts,
        &health_snap,
        now_ms,
        next_midnight_ms,
        true,
    );
    shared.publish_status(running_status);

    let outcome = process_session_material(shared, &engine_cfg, &material, start_invalidation);

    shared.running.store(false, Ordering::Release);

    // Refresh status after completing/failing this session so observers see up-to-date counts and pauses.
    if let Ok(fresh) = shared.with_truth_ro({
        let s = Arc::new(());
        let _ = s;
        // Re-read status in helper below.
        let now_after = shared.cfg.now_ms();
        let (ds, _) = local_day_bounds_ms(now_after);
        let qm = shared.cfg.quiet_ms;
        let rd = shared.cfg.reflect_run_dir.clone();
        move |truth| {
            Ok((
                truth.access_policy()?.agent_mode,
                truth.reflect_consent()?,
                truth.reflect_status_counts(&ReflectStatusCountsRequest {
                    now_ms: now_after,
                    day_start_ms: ds,
                    quiet_ms: qm,
                    max_session_failures: REFLECT_MAX_SESSION_FAILURES,
                    reflect_run_dir: Some(rd),
                })?,
            ))
        }
    }) {
        let now_after = shared.cfg.now_ms();
        let (_, nm) = local_day_bounds_ms(now_after);
        let cur_choice = shared.current_choice();
        let cur_health = shared.lock_health().clone();
        shared.publish_status(assemble_reflect_status(
            &cur_choice,
            fresh.0,
            &fresh.1,
            &fresh.2,
            &cur_health,
            now_after,
            nm,
            false,
        ));
    }

    outcome
}

/// Unified pre-call gate shared by both local-agent sample dry-runs and real chunk calls (§10.8):
/// atomically checks `pause_count`, `cancel`, and `invalidation_seq == start_invalidation` and
/// registers `active_call` under `send_gate`, then re-checks closing, writer halt, and engine pause
/// so no process or HTTP request can start after revocation, reload, purge, pause, or shutdown.
fn try_begin_model_call<'a>(
    shared: &'a Shared,
    engine_id: &str,
    cancel: &Arc<AtomicBool>,
    start_invalidation: u64,
) -> Result<ActiveCancelGuard<'a>, StepOutcome> {
    let Some(guard) =
        ActiveCancelGuard::try_register(shared, engine_id, cancel, start_invalidation)
    else {
        return Err(if shared.is_closing() {
            StepOutcome::Stop
        } else if shared.is_send_paused() {
            StepOutcome::SleepUntil(None)
        } else {
            StepOutcome::ProcessedOne
        });
    };
    if shared.is_closing() {
        return Err(StepOutcome::Stop);
    }
    if shared.writer.halted_reason().is_some() || shared.is_send_paused() {
        return Err(StepOutcome::SleepUntil(None));
    }
    if cancel.load(Ordering::SeqCst)
        || shared.invalidation_seq() != start_invalidation
        || shared.is_engine_paused(engine_id, shared.cfg.now_ms())
    {
        return Err(StepOutcome::ProcessedOne);
    }
    Ok(guard)
}

/// Verify in-memory runtime gates (shutdown, writer halt, send pause, cancellation, invalidation,
/// engine pause, and live config `engine_id` mapping) without touching SQLite.
fn verify_runtime_gates(
    shared: &Shared,
    provider: SourceProvider,
    engine_id: &str,
    engine_name: &str,
    cancel: &Arc<AtomicBool>,
    start_invalidation: u64,
) -> Result<(), StepOutcome> {
    let provider_str = provider.as_str();
    if shared.is_closing() {
        return Err(StepOutcome::Stop);
    }
    if shared.writer.halted_reason().is_some() || shared.is_send_paused() {
        return Err(StepOutcome::SleepUntil(None));
    }
    if cancel.load(Ordering::SeqCst)
        || shared.invalidation_seq() != start_invalidation
        || shared.is_engine_paused(engine_id, shared.cfg.now_ms())
    {
        debug!(
            code = "cancelled",
            provider = provider_str,
            engine = engine_name,
            "discarded reflection session due to cancellation or engine pause"
        );
        return Err(StepOutcome::ProcessedOne);
    }

    // Verify live config still maps this source to the exact same `engine_id`.
    let config_still_matches = match shared.current_choice() {
        ReflectChoice::Enabled(sel) => sel
            .get(provider)
            .is_some_and(|c| c.engine_id() == engine_id),
        _ => false,
    };
    if !config_still_matches {
        debug!(
            code = "engine_changed",
            provider = provider_str,
            engine = engine_name,
            "discarded reflection session due to config change"
        );
        return Err(StepOutcome::ProcessedOne);
    }
    Ok(())
}

/// Re-load the session's full reflection material and compare the ENTIRE [`ReflectMaterial`]
/// against the snapshot taken at the start of this round (all chunks, chunk count, turns,
/// assistant previews, attached `existing_memories`, `seen_messages`, project, engine, and
/// consent revision, §10.8).
///
/// Any mismatch discards the entire session without counting as failure and defers the session
/// so other waiting sessions can proceed.
#[allow(clippy::too_many_lines)]
fn verify_whole_material_unchanged(
    shared: &Shared,
    material: &siltbed_core::reflect::ReflectMaterial,
    engine_id: &str,
    engine_name: &str,
    cancel: &Arc<AtomicBool>,
    start_invalidation: u64,
) -> Result<(), StepOutcome> {
    verify_runtime_gates(
        shared,
        material.provider,
        engine_id,
        engine_name,
        cancel,
        start_invalidation,
    )?;
    let provider_str = material.provider.as_str();

    let fresh_material = {
        let sid = material.session_id.clone();
        let rev = material.consent_revision;
        let now_check = shared.cfg.now_ms();
        let run_dir = shared.cfg.reflect_run_dir.clone();
        shared.with_truth_ro(move |truth| {
            truth.load_reflect_material(&ReflectMaterialRequest {
                session_id: sid,
                expected_consent_revision: Some(rev),
                now_ms: now_check,
                reflect_run_dir: Some(run_dir),
            })
        })
    };
    match fresh_material {
        Ok(ReflectMaterialOutcome::Ready(fresh)) => {
            if fresh != *material {
                debug!(
                    code = "material_changed",
                    provider = provider_str,
                    engine = engine_name,
                    "discarded and deferred reflection session because whole material changed"
                );
                if shared.is_closing() {
                    return Err(StepOutcome::Stop);
                }
                if shared.is_send_paused() {
                    return Err(StepOutcome::SleepUntil(None));
                }
                if !cancel.load(Ordering::SeqCst) && shared.invalidation_seq() == start_invalidation
                {
                    shared.defer_session(&material.session_id, shared.cfg.now_ms());
                }
                return Err(StepOutcome::ProcessedOne);
            }
            Ok(())
        }
        Ok(ReflectMaterialOutcome::Aborted(reason)) => {
            debug!(
                code = abort_reason_code(reason),
                provider = provider_str,
                engine = engine_name,
                "discarded reflection session on re-materialization"
            );
            if shared.is_closing() {
                return Err(StepOutcome::Stop);
            }
            if shared.is_send_paused() {
                return Err(StepOutcome::SleepUntil(None));
            }
            if !cancel.load(Ordering::SeqCst)
                && shared.invalidation_seq() == start_invalidation
                && !is_external_cancellation_abort(reason)
            {
                shared.defer_session(&material.session_id, shared.cfg.now_ms());
            }
            Err(StepOutcome::ProcessedOne)
        }
        Err(err) => {
            warn!(
                code = store_error_code(&err),
                provider = provider_str,
                engine = engine_name,
                "material reload failed"
            );
            shared.defer_session(&material.session_id, shared.cfg.now_ms());
            Err(StepOutcome::ProcessedOne)
        }
    }
}

#[allow(clippy::too_many_lines)]
fn process_session_material(
    shared: &Arc<Shared>,
    engine_cfg: &ReflectEngineConfig,
    material: &siltbed_core::reflect::ReflectMaterial,
    start_invalidation: u64,
) -> StepOutcome {
    let cancel = Arc::new(AtomicBool::new(false));
    let engine: Arc<dyn ReflectEngine> =
        (shared.cfg.engine_factory)(engine_cfg, &shared.cfg.runtime_paths);
    let schema = reflect_output_schema();
    let engine_id = engine_cfg.engine_id();
    let engine_name = engine_cfg.name();
    let provider_str = material.provider.as_str();
    let mut start_pause_gen = shared.engine_pause_generation(&engine_id);

    let local_program: Option<&Path> = if shared.cfg.probe_local_agents {
        match engine_cfg {
            ReflectEngineConfig::ClaudeCode(local) | ReflectEngineConfig::Codex(local) => {
                Some(Path::new(&local.program))
            }
            ReflectEngineConfig::OpenAiCompatible(_) => None,
        }
    } else {
        None
    };

    // Local-agent startup / binary-change / post-leak sample dry-run (§10.8):
    // runs ONLY after consent, access policy, limits, and candidate eligibility have all passed,
    // uses the exact same `try_begin_model_call` gate as real chunks, and verifies the program
    // fingerprint both BEFORE and AFTER the sample run.
    let verified_program_fp: Option<ProgramFingerprint> = if let Some(prog) = local_program {
        let fp_before = match fingerprint_program(prog) {
            Ok(fp) => fp,
            Err(err) => {
                return handle_reflect_error(
                    shared,
                    &material.session_id,
                    provider_str,
                    engine_name,
                    &engine_id,
                    engine_cfg.kind(),
                    err,
                );
            }
        };
        if !shared.is_program_verified(&engine_id, fp_before) {
            let mut active_guard =
                match try_begin_model_call(shared, &engine_id, &cancel, start_invalidation) {
                    Ok(g) => g,
                    Err(outcome) => return outcome,
                };
            let probe_control = active_guard.make_control(&cancel, None, Some(&shared.closing));
            let probe_deadline = Instant::now() + shared.cfg.call_timeout;
            let probe_res = run_sample_probe_with_control(&*engine, probe_deadline, &probe_control);
            drop(probe_control);
            drop(active_guard);

            match probe_res {
                Ok(_) => {
                    if shared.is_closing() {
                        return StepOutcome::Stop;
                    }
                    if cancel.load(Ordering::SeqCst)
                        || shared.is_send_paused()
                        || shared.invalidation_seq() != start_invalidation
                    {
                        return if shared.is_send_paused() {
                            StepOutcome::SleepUntil(None)
                        } else {
                            StepOutcome::ProcessedOne
                        };
                    }
                    if shared.engine_pause_generation(&engine_id) != start_pause_gen {
                        // A concurrent `session_left_behind` pause arrived during the probe.
                        return StepOutcome::ProcessedOne;
                    }
                    // Verify the program file did NOT change during the sample probe (§10.8).
                    match fingerprint_program(prog) {
                        Ok(fp_after) if fp_after == fp_before => {
                            shared.mark_program_verified(&engine_id, fp_before);
                            shared
                                .lock_health()
                                .entry(engine_id.clone())
                                .or_default()
                                .clear_after_probe_success(start_pause_gen);
                            start_pause_gen = shared.engine_pause_generation(&engine_id);
                        }
                        Ok(_) => {
                            shared.invalidate_verified_program(&engine_id);
                            debug!(
                                code = "program_changed",
                                provider = provider_str,
                                engine = engine_name,
                                "discarded reflection round because local agent binary changed during sample"
                            );
                            return StepOutcome::ProcessedOne;
                        }
                        Err(err) => {
                            shared.invalidate_verified_program(&engine_id);
                            return handle_reflect_error(
                                shared,
                                &material.session_id,
                                provider_str,
                                engine_name,
                                &engine_id,
                                engine_cfg.kind(),
                                err,
                            );
                        }
                    }
                }
                Err(ReflectError::SessionLeftBehind) => {
                    shared.pause_session_left_behind(engine_cfg.kind(), Some(&engine_id));
                    return if shared.is_closing() {
                        StepOutcome::Stop
                    } else if shared.is_send_paused() {
                        StepOutcome::SleepUntil(None)
                    } else {
                        StepOutcome::ProcessedOne
                    };
                }
                Err(ReflectError::SessionCheckIncomplete) => {
                    // Always record pause BEFORE checking cancellation/pause gates (§10.8).
                    let now_ms = shared.cfg.now_ms();
                    shared
                        .lock_health()
                        .entry(engine_id.clone())
                        .or_default()
                        .record_pause(
                            now_ms,
                            ReflectError::SessionCheckIncomplete.code(),
                            None,
                            shared.cfg.retry_initial,
                            shared.cfg.retry_max,
                        );
                    warn!(
                        code = ReflectError::SessionCheckIncomplete.code(),
                        provider = provider_str,
                        engine = engine_name,
                        "paused reflection engine after incomplete leftover session check during sample"
                    );
                    return if shared.is_closing() {
                        StepOutcome::Stop
                    } else if shared.is_send_paused() {
                        StepOutcome::SleepUntil(None)
                    } else {
                        StepOutcome::ProcessedOne
                    };
                }
                Err(ReflectError::Cancelled) => {
                    return if shared.is_closing() {
                        StepOutcome::Stop
                    } else if shared.is_send_paused() {
                        StepOutcome::SleepUntil(None)
                    } else {
                        StepOutcome::ProcessedOne
                    };
                }
                Err(err) => {
                    if shared.is_closing() {
                        return StepOutcome::Stop;
                    }
                    let externally_cancelled = shared.is_send_paused()
                        || shared.invalidation_seq() != start_invalidation
                        || shared.is_engine_paused(&engine_id, shared.cfg.now_ms());
                    if externally_cancelled {
                        return if shared.is_send_paused() {
                            StepOutcome::SleepUntil(None)
                        } else {
                            StepOutcome::ProcessedOne
                        };
                    }
                    // Sample dry-run failure pauses the engine (not counted against user sessions).
                    let now_ms = shared.cfg.now_ms();
                    shared
                        .lock_health()
                        .entry(engine_id.clone())
                        .or_default()
                        .record_pause(
                            now_ms,
                            err.code(),
                            err.retry_after(),
                            shared.cfg.retry_initial,
                            shared.cfg.retry_max,
                        );
                    warn!(
                        code = err.code(),
                        provider = provider_str,
                        engine = engine_name,
                        "paused reflection engine after sample probe failure"
                    );
                    return StepOutcome::ProcessedOne;
                }
            }
        }
        Some(fp_before)
    } else {
        None
    };

    let mut all_proposals: Vec<ReflectProposalInput> = Vec::new();

    for chunk in &material.chunks {
        // Re-verify whole material before EVERY chunk (§10.8).
        if let Err(outcome) = verify_whole_material_unchanged(
            shared,
            material,
            &engine_id,
            engine_name,
            &cancel,
            start_invalidation,
        ) {
            return outcome;
        }

        let Ok(prompt) = build_prompt(&chunk.turns, &material.existing_memories) else {
            return handle_reflect_error(
                shared,
                &material.session_id,
                provider_str,
                engine_name,
                &engine_id,
                engine_cfg.kind(),
                ReflectError::BadOutput,
            );
        };

        // Re-verify local agent program fingerprint right before EVERY real call (§10.8).
        if let (Some(prog), Some(expected_fp)) = (local_program, verified_program_fp) {
            match fingerprint_program(prog) {
                Ok(cur_fp)
                    if cur_fp == expected_fp && shared.is_program_verified(&engine_id, cur_fp) => {}
                Ok(_) => {
                    shared.invalidate_verified_program(&engine_id);
                    debug!(
                        code = "program_changed",
                        provider = provider_str,
                        engine = engine_name,
                        "discarded reflection round because local agent binary changed before real call"
                    );
                    return StepOutcome::ProcessedOne;
                }
                Err(err) => {
                    shared.invalidate_verified_program(&engine_id);
                    return handle_reflect_error(
                        shared,
                        &material.session_id,
                        provider_str,
                        engine_name,
                        &engine_id,
                        engine_cfg.kind(),
                        err,
                    );
                }
            }
        }

        // Unified pre-call gate: check invalidation/pause and register `active_call` atomically.
        let mut active_guard =
            match try_begin_model_call(shared, &engine_id, &cancel, start_invalidation) {
                Ok(g) => g,
                Err(outcome) => return outcome,
            };

        let call_control =
            active_guard.make_control(&cancel, verified_program_fp, Some(&shared.closing));
        let deadline = Instant::now() + shared.cfg.call_timeout;
        // Model call runs with ZERO locks and ZERO DB connections held.
        // Local CLI engines re-verify `verified_program_fp` right before `spawn()` AND right after
        // `spawn()` succeeds before writing a single byte to stdin (§10.8). Post-call leftover
        // verification uses `shared.closing` (daemon shutdown) rather than per-call `cancel`.
        let call_result = engine.complete_with_control(&prompt, &schema, deadline, &call_control);
        drop(call_control);
        drop(active_guard);

        let raw_output = match call_result {
            Ok(out) => out,
            Err(ReflectError::SessionLeftBehind) => {
                shared.pause_session_left_behind(engine_cfg.kind(), Some(&engine_id));
                return if shared.is_closing() {
                    StepOutcome::Stop
                } else if shared.is_send_paused() {
                    StepOutcome::SleepUntil(None)
                } else {
                    StepOutcome::ProcessedOne
                };
            }
            Err(ReflectError::SessionCheckIncomplete) => {
                // Always record pause BEFORE checking cancellation/pause gates (§10.8).
                let now_ms = shared.cfg.now_ms();
                shared
                    .lock_health()
                    .entry(engine_id.clone())
                    .or_default()
                    .record_pause(
                        now_ms,
                        ReflectError::SessionCheckIncomplete.code(),
                        None,
                        shared.cfg.retry_initial,
                        shared.cfg.retry_max,
                    );
                warn!(
                    code = ReflectError::SessionCheckIncomplete.code(),
                    provider = provider_str,
                    engine = engine_name,
                    "paused reflection engine after incomplete leftover session check"
                );
                return if shared.is_closing() {
                    StepOutcome::Stop
                } else if shared.is_send_paused() {
                    StepOutcome::SleepUntil(None)
                } else {
                    StepOutcome::ProcessedOne
                };
            }
            Err(ReflectError::ProgramChanged) => {
                shared.invalidate_verified_program(&engine_id);
                debug!(
                    code = "program_changed",
                    provider = provider_str,
                    engine = engine_name,
                    "discarded reflection round because local agent binary changed before sending input"
                );
                return StepOutcome::ProcessedOne;
            }
            Err(ReflectError::Cancelled) => {
                debug!(
                    code = "cancelled",
                    provider = provider_str,
                    engine = engine_name,
                    "reflection model call cancelled; discarding session"
                );
                return if shared.is_closing() {
                    StepOutcome::Stop
                } else if shared.is_send_paused() {
                    StepOutcome::SleepUntil(None)
                } else {
                    StepOutcome::ProcessedOne
                };
            }
            Err(err) => {
                if shared.is_closing() {
                    return StepOutcome::Stop;
                }
                let externally_cancelled = shared.is_send_paused()
                    || shared.invalidation_seq() != start_invalidation
                    || shared.is_engine_paused(&engine_id, shared.cfg.now_ms());
                if externally_cancelled {
                    return if shared.is_send_paused() {
                        StepOutcome::SleepUntil(None)
                    } else {
                        StepOutcome::ProcessedOne
                    };
                }
                return handle_reflect_error(
                    shared,
                    &material.session_id,
                    provider_str,
                    engine_name,
                    &engine_id,
                    engine_cfg.kind(),
                    err,
                );
            }
        };

        if shared.is_closing() {
            return StepOutcome::Stop;
        }
        if cancel.load(Ordering::SeqCst)
            || shared.is_send_paused()
            || shared.invalidation_seq() != start_invalidation
        {
            return if shared.is_send_paused() {
                StepOutcome::SleepUntil(None)
            } else {
                StepOutcome::ProcessedOne
            };
        }

        match parse_and_verify(&raw_output, &chunk.turns, &material.existing_memories) {
            Ok(parsed) => {
                all_proposals.extend(parsed.proposals);
            }
            Err(err) => {
                return handle_reflect_error(
                    shared,
                    &material.session_id,
                    provider_str,
                    engine_name,
                    &engine_id,
                    engine_cfg.kind(),
                    err,
                );
            }
        }
    }

    // All chunks succeeded: check in-memory runtime gates before submitting the write job; the
    // final whole-material comparison runs atomically inside `write_reflect_proposals` (§10.8).
    if let Err(outcome) = verify_runtime_gates(
        shared,
        material.provider,
        &engine_id,
        engine_name,
        &cancel,
        start_invalidation,
    ) {
        return outcome;
    }

    let write_req = WriteReflectProposalsRequest {
        session_id: material.session_id.clone(),
        expected_consent_revision: material.consent_revision,
        engine_id: engine_id.clone(),
        seen_messages: material.seen_messages.clone(),
        proposals: all_proposals,
        expected_material: Some(material.clone()),
        reflect_run_dir: Some(shared.cfg.reflect_run_dir.clone()),
    };
    let write_now = shared.cfg.now_ms();
    let shared_for_write = Arc::clone(shared);
    let cancel_for_write = Arc::clone(&cancel);
    match shared.writer.run_blocking(Priority::Low, move |truth| {
        let Some(_write_guard) =
            ActiveWriteGuard::try_begin(&shared_for_write, &cancel_for_write, start_invalidation)
        else {
            return Ok(ReflectWriteResult::Cancelled);
        };
        truth
            .write_reflect_proposals(&write_req, write_now)
            .map(ReflectWriteResult::Outcome)
    }) {
        Ok(ReflectWriteResult::Cancelled) => {
            debug!(
                code = "cancelled",
                provider = provider_str,
                engine = engine_name,
                "reflection write skipped because session was invalidated before write began"
            );
            if shared.is_closing() {
                StepOutcome::Stop
            } else if shared.is_send_paused() {
                StepOutcome::SleepUntil(None)
            } else {
                StepOutcome::ProcessedOne
            }
        }
        Ok(ReflectWriteResult::Outcome(WriteReflectProposalsOutcome::Committed(report))) => {
            shared.clear_session_deferral(&material.session_id);
            shared
                .lock_health()
                .entry(engine_id)
                .or_default()
                .reset_on_success(start_pause_gen);
            info!(
                provider = provider_str,
                engine = engine_name,
                written = report.written.len(),
                dropped = report.dropped.len(),
                "completed background reflection for session"
            );
            StepOutcome::ProcessedOne
        }
        Ok(ReflectWriteResult::Outcome(WriteReflectProposalsOutcome::Aborted(reason))) => {
            debug!(
                code = abort_reason_code(reason),
                provider = provider_str,
                engine = engine_name,
                "reflection write aborted during atomic recheck"
            );
            if shared.is_closing() {
                return StepOutcome::Stop;
            }
            if shared.is_send_paused() {
                return StepOutcome::SleepUntil(None);
            }
            if !cancel.load(Ordering::SeqCst)
                && shared.invalidation_seq() == start_invalidation
                && !is_external_cancellation_abort(reason)
            {
                shared.defer_session(&material.session_id, shared.cfg.now_ms());
            }
            StepOutcome::ProcessedOne
        }
        Err(WriterError::ShuttingDown) => StepOutcome::Stop,
        Err(WriterError::Halted) => StepOutcome::SleepUntil(None),
        Err(err) => {
            warn!(
                code = writer_error_code(&err),
                provider = provider_str,
                engine = engine_name,
                "reflection write job failed"
            );
            shared.defer_session(&material.session_id, shared.cfg.now_ms());
            StepOutcome::ProcessedOne
        }
    }
}

fn is_external_cancellation_abort(reason: ReflectAbortReason) -> bool {
    matches!(
        reason,
        ReflectAbortReason::HumanOnly
            | ReflectAbortReason::NoConsent
            | ReflectAbortReason::ConsentChanged
            | ReflectAbortReason::EngineChanged
    )
}

#[allow(clippy::too_many_arguments)]
fn handle_reflect_error(
    shared: &Shared,
    session_id: &SessionId,
    provider: &str,
    engine_name: &str,
    engine_id: &str,
    engine_kind: ReflectEngineKind,
    err: ReflectError,
) -> StepOutcome {
    let now_ms = shared.cfg.now_ms();
    let code = err.code();
    match err {
        ReflectError::BadOutput | ReflectError::ExitFailed => {
            let sid = session_id.clone();
            let rec = shared.writer.run_blocking(Priority::Low, move |truth| {
                truth.record_reflect_session_failure(&sid, code, now_ms)
            });
            match rec {
                Ok(Some(ref r)) => {
                    shared.clear_session_deferral(session_id);
                    let reached_skip = r.consecutive_failures >= REFLECT_MAX_SESSION_FAILURES;
                    warn!(
                        code,
                        provider,
                        engine = engine_name,
                        session_skipped = reached_skip,
                        "background reflection session failed"
                    );
                    if reached_skip {
                        let mut health_map = shared.lock_health();
                        let entry = health_map.entry(engine_id.to_owned()).or_default();
                        entry.consecutive_failed_sessions =
                            entry.consecutive_failed_sessions.saturating_add(1);
                        if entry.consecutive_failed_sessions >= CONSECUTIVE_FAILED_SESSIONS_TO_PAUSE
                        {
                            entry.consecutive_failed_sessions = 0;
                            entry.record_pause(
                                now_ms,
                                code,
                                None,
                                shared.cfg.retry_initial,
                                shared.cfg.retry_max,
                            );
                            warn!(
                                code,
                                provider,
                                engine = engine_name,
                                "paused reflection engine after consecutive skipped sessions"
                            );
                        }
                    }
                    StepOutcome::ProcessedOne
                }
                Ok(None) => {
                    warn!(
                        code,
                        provider,
                        engine = engine_name,
                        "reflection session failure record made no progress; deferring session"
                    );
                    shared.defer_session(session_id, now_ms);
                    StepOutcome::ProcessedOne
                }
                Err(WriterError::ShuttingDown) => StepOutcome::Stop,
                Err(WriterError::Halted) => StepOutcome::SleepUntil(None),
                Err(werr) => {
                    warn!(
                        code = writer_error_code(&werr),
                        provider,
                        engine = engine_name,
                        "failed to persist reflection session failure; deferring session"
                    );
                    shared.defer_session(session_id, now_ms);
                    StepOutcome::ProcessedOne
                }
            }
        }
        ReflectError::Cancelled => StepOutcome::ProcessedOne,
        ReflectError::ProgramChanged => {
            shared.invalidate_verified_program(engine_id);
            StepOutcome::ProcessedOne
        }
        ReflectError::SessionLeftBehind => {
            shared.pause_session_left_behind(engine_kind, Some(engine_id));
            StepOutcome::ProcessedOne
        }
        other => {
            let mut health_map = shared.lock_health();
            let entry = health_map.entry(engine_id.to_owned()).or_default();
            entry.record_pause(
                now_ms,
                other.code(),
                other.retry_after(),
                shared.cfg.retry_initial,
                shared.cfg.retry_max,
            );
            warn!(
                code = other.code(),
                provider,
                engine = engine_name,
                "paused reflection engine after error"
            );
            StepOutcome::ProcessedOne
        }
    }
}

fn prune_stale_engine_health(shared: &Shared, next_choice: &ReflectChoice) {
    let mut health = shared.lock_health();
    let mut verified = shared.lock_verified_programs();
    match next_choice {
        ReflectChoice::Enabled(sel) => {
            let keep: std::collections::HashSet<String> = sel
                .sources()
                .values()
                .map(ReflectEngineConfig::engine_id)
                .collect();
            health.retain(|eid, _| keep.contains(eid));
            verified.retain(|eid, _| keep.contains(eid));
        }
        ReflectChoice::Off | ReflectChoice::Invalid { .. } => {
            health.clear();
            verified.clear();
        }
    }
}

fn wait_for_wakeup(shared: &Shared, next_wake_ms: Option<i64>) {
    let mut wake = shared.lock_wake();
    loop {
        if wake.closing || wake.dirty {
            return;
        }
        let Some(target_ms) = next_wake_ms else {
            // No scheduled pause expiry, quiet period expiry, or midnight retry: sleep completely
            // until externally woken (zero polling, §10.5).
            wake = shared
                .wake_cv
                .wait(wake)
                .unwrap_or_else(PoisonError::into_inner);
            continue;
        };
        let now_ms = shared.cfg.now_ms();
        if now_ms >= target_ms {
            return;
        }
        let diff_ms = u64::try_from(target_ms - now_ms).unwrap_or(0);
        let (next_guard, res) = shared
            .wake_cv
            .wait_timeout(wake, Duration::from_millis(diff_ms))
            .unwrap_or_else(PoisonError::into_inner);
        wake = next_guard;
        if res.timed_out() {
            return;
        }
    }
}

fn load_reflect_choice(paths: &SiltbedPaths) -> ReflectChoice {
    let cfg_path = paths.config_file();
    let meta = match fs::symlink_metadata(&cfg_path) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return ReflectChoice::Off,
        Err(_) => {
            return ReflectChoice::Invalid {
                reason: "config_unreadable",
            };
        }
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return ReflectChoice::Invalid {
            reason: "config_unreadable",
        };
    }
    if meta.len() > MAX_CONFIG_FILE_BYTES {
        return ReflectChoice::Invalid {
            reason: "config_too_large",
        };
    }
    let Ok(text) = fs::read_to_string(&cfg_path) else {
        return ReflectChoice::Invalid {
            reason: "config_unreadable",
        };
    };
    config::parse(&text)
}

#[allow(clippy::too_many_arguments)]
fn assemble_reflect_status(
    choice: &ReflectChoice,
    agent_mode: AgentAccessMode,
    consent_state: &ReflectConsentState,
    counts: &ReflectStatusCounts,
    health: &HashMap<String, EngineHealth>,
    now_ms: i64,
    next_midnight_ms: i64,
    is_running: bool,
) -> ReflectStatus {
    let sources = match choice {
        ReflectChoice::Enabled(sel) => build_source_statuses(sel, consent_state, health, now_ms),
        ReflectChoice::Off | ReflectChoice::Invalid { .. } => Vec::new(),
    };

    let state = match choice {
        ReflectChoice::Off => ReflectWorkerState::Off,
        ReflectChoice::Invalid { reason } => ReflectWorkerState::ConfigInvalid {
            reason: (*reason).to_owned(),
        },
        ReflectChoice::Enabled(_) => {
            if agent_mode == AgentAccessMode::HumanOnly {
                ReflectWorkerState::HumanOnly
            } else if consent_state.active.is_none() {
                ReflectWorkerState::AwaitingConsent
            } else {
                let consented_sources: Vec<&ReflectSourceStatus> =
                    sources.iter().filter(|s| s.consented).collect();
                if consented_sources.is_empty() {
                    ReflectWorkerState::ConsentMismatch
                } else if counts.pending_proposals >= REFLECT_PENDING_PROPOSAL_LIMIT {
                    ReflectWorkerState::PausedPendingLimit
                } else if counts.reflected_today >= REFLECT_DAILY_SESSION_LIMIT {
                    ReflectWorkerState::PausedDailyLimit {
                        retry_at_ms: Some(next_midnight_ms),
                    }
                } else if is_running {
                    ReflectWorkerState::Running
                } else if consented_sources.iter().all(|s| s.pause_reason.is_some()) {
                    let earliest = consented_sources
                        .iter()
                        .min_by_key(|s| s.retry_at_ms.unwrap_or(i64::MAX))
                        .unwrap();
                    ReflectWorkerState::Paused {
                        reason: earliest
                            .pause_reason
                            .clone()
                            .unwrap_or_else(|| "paused".to_owned()),
                        retry_at_ms: earliest.retry_at_ms,
                    }
                } else {
                    ReflectWorkerState::Idle
                }
            }
        }
    };

    ReflectStatus {
        state,
        consent: consent_state.active.clone(),
        consent_revision: consent_state.revision,
        sources,
        daily_limit: REFLECT_DAILY_SESSION_LIMIT,
        pending_limit: REFLECT_PENDING_PROPOSAL_LIMIT,
        reflected_today: counts.reflected_today,
        waiting_sessions: counts.waiting_sessions,
        waiting_new_sessions: counts.waiting_new_sessions,
        waiting_backlog_sessions: counts.waiting_backlog_sessions,
        pending_proposals: counts.pending_proposals,
        approved_proposals: counts.approved_proposals,
        dismissed_proposals: counts.dismissed_proposals,
        total_proposals: counts.total_proposals,
        approval_rate: counts.approval_rate(),
        blocked_sessions: counts.blocked_sessions,
        failed_sessions: counts.failed_sessions,
        reload_applied: None,
    }
}

fn build_source_statuses(
    sel: &ReflectSelection,
    consent_state: &ReflectConsentState,
    health: &HashMap<String, EngineHealth>,
    now_ms: i64,
) -> Vec<ReflectSourceStatus> {
    let consent_by_provider: BTreeMap<SourceProvider, &str> = consent_state
        .active
        .as_ref()
        .map(|c| {
            c.sources
                .iter()
                .map(|s| (s.provider, s.engine_id.as_str()))
                .collect()
        })
        .unwrap_or_default();

    sel.sources()
        .iter()
        .map(|(&provider, cfg)| {
            let eid = cfg.engine_id();
            let (consented, consent_mismatch) = match consent_by_provider.get(&provider) {
                Some(&c_eid) if c_eid == eid => (true, false),
                Some(_) => (false, true),
                None => (false, false),
            };
            let (pause_reason, retry_at_ms) =
                match health.get(&eid).and_then(|h| h.active_pause(now_ms)) {
                    Some((r, until)) => (Some(r.to_owned()), Some(until)),
                    None => (None, None),
                };
            ReflectSourceStatus {
                provider,
                engine_name: cfg.name().to_owned(),
                engine_id: eid,
                engine_kind: cfg.kind(),
                destination: cfg.destination(),
                model: cfg.effective_model().to_owned(),
                additional_party: cfg.is_additional_party_for(provider),
                consented,
                consent_mismatch,
                pause_reason,
                retry_at_ms,
            }
        })
        .collect()
}

fn abort_reason_code(reason: ReflectAbortReason) -> &'static str {
    match reason {
        ReflectAbortReason::HumanOnly => "human_only",
        ReflectAbortReason::NoConsent => "no_consent",
        ReflectAbortReason::ConsentChanged => "consent_changed",
        ReflectAbortReason::EngineChanged => "engine_changed",
        ReflectAbortReason::SessionNotFound => "session_not_found",
        ReflectAbortReason::SessionBlocked => "session_blocked",
        ReflectAbortReason::SessionNotEligible => "session_not_eligible",
        ReflectAbortReason::ProjectNotAllowed => "project_not_allowed",
        ReflectAbortReason::MaterialChanged => "material_changed",
    }
}

fn writer_error_code(err: &WriterError) -> &'static str {
    match err {
        WriterError::Store(s) => store_error_code(s),
        WriterError::Halted => "writer_halted",
        WriterError::ShuttingDown => "shutting_down",
        WriterError::JobPanicked => "writer_panicked",
    }
}

/// Compute `(local_day_start_ms, next_local_midnight_ms)` for `now_ms` using the system local timezone.
#[cfg(unix)]
pub(crate) fn local_day_bounds_ms(now_ms: i64) -> (i64, i64) {
    const DAY_MS: i64 = 24 * 60 * 60 * 1_000;
    let secs = now_ms.div_euclid(1_000);
    #[allow(clippy::useless_conversion, irrefutable_let_patterns)]
    let Ok(t) = libc::time_t::try_from(secs) else {
        let start = now_ms.div_euclid(DAY_MS).saturating_mul(DAY_MS);
        return (start, start.saturating_add(DAY_MS));
    };
    let mut tm = std::mem::MaybeUninit::<libc::tm>::zeroed();
    // SAFETY: `t` and `tm` are valid pointers; `localtime_r` is thread-safe.
    #[allow(unsafe_code)]
    let res = unsafe { libc::localtime_r(&raw const t, tm.as_mut_ptr()) };
    if res.is_null() {
        let start = now_ms.div_euclid(DAY_MS).saturating_mul(DAY_MS);
        return (start, start.saturating_add(DAY_MS));
    }
    // SAFETY: `localtime_r` succeeded and initialized `tm`.
    #[allow(unsafe_code)]
    let mut start_tm = unsafe { tm.assume_init() };
    start_tm.tm_hour = 0;
    start_tm.tm_min = 0;
    start_tm.tm_sec = 0;
    start_tm.tm_isdst = -1;
    // SAFETY: `start_tm` is initialized.
    #[allow(unsafe_code)]
    let start_secs = unsafe { libc::mktime(&raw mut start_tm) };

    let mut next_tm = start_tm;
    next_tm.tm_mday += 1;
    next_tm.tm_hour = 0;
    next_tm.tm_min = 0;
    next_tm.tm_sec = 0;
    next_tm.tm_isdst = -1;
    // SAFETY: `next_tm` is initialized.
    #[allow(unsafe_code)]
    let next_secs = unsafe { libc::mktime(&raw mut next_tm) };

    if start_secs == -1 || next_secs == -1 || next_secs <= start_secs {
        let start = now_ms.div_euclid(DAY_MS).saturating_mul(DAY_MS);
        return (start, start.saturating_add(DAY_MS));
    }
    #[allow(clippy::useless_conversion)]
    let start_ms = i64::from(start_secs).saturating_mul(1_000);
    #[allow(clippy::useless_conversion)]
    let next_ms = i64::from(next_secs).saturating_mul(1_000);
    (start_ms, next_ms)
}

#[cfg(not(unix))]
pub(crate) fn local_day_bounds_ms(now_ms: i64) -> (i64, i64) {
    const DAY_MS: i64 = 24 * 60 * 60 * 1_000;
    let start = now_ms.div_euclid(DAY_MS).saturating_mul(DAY_MS);
    (start, start.saturating_add(DAY_MS))
}
