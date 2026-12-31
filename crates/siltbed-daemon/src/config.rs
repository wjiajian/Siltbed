//! Configuration for `memoryd` (§3.13, §3.14, §4.5).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use siltbed_adapters::VendorHomes;
use siltbed_core::paths::SiltbedPaths;
use siltbed_core::reflect::REFLECT_QUIET_MS;
use siltbed_embed::catalog::BuiltinModel;
use siltbed_embed::{Embedder, LocalEmbedder};
use siltbed_reflect::config::ReflectEngineConfig;
use siltbed_reflect::{ConfiguredReflectEngine, ReflectEngine, ReflectRuntimePaths};

use crate::clock::{Clock, system_clock};

/// Default interval between periodic `sweep_evidence` runs (1 hour, §3.13).
pub const DEFAULT_SWEEP_INTERVAL: Duration = Duration::from_hours(1);

/// Default delay before the first periodic backup and pending-cleanup check (10 minutes, §3.13).
pub const DEFAULT_BACKUP_INITIAL_DELAY: Duration = Duration::from_mins(10);

/// Default interval between periodic backup and pending-cleanup checks (1 hour, §3.13).
pub const DEFAULT_BACKUP_CHECK_INTERVAL: Duration = Duration::from_hours(1);

/// Default minimum age before taking a new periodic backup (24 hours, §3.13).
pub const DEFAULT_BACKUP_MIN_AGE_MS: i64 = 24 * 60 * 60 * 1_000;

/// Default maximum time to wait for in-flight RPC requests during shutdown (5 seconds, §3.13).
pub const DEFAULT_SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

/// Default initial backoff when opening `index.db` fails (1 second, §3.13).
pub const DEFAULT_INDEX_RETRY_INITIAL: Duration = Duration::from_secs(1);

/// Default maximum backoff when opening `index.db` fails (60 seconds, §3.13).
pub const DEFAULT_INDEX_RETRY_MAX: Duration = Duration::from_secs(60);

/// Default pending entity threshold before starting background embedding (32 entities, §4.5).
pub const DEFAULT_VECTOR_MIN_PENDING: usize = 32;

/// Default maximum time a pending event waits before starting background embedding (5 minutes, §4.5).
pub const DEFAULT_VECTOR_MAX_WAIT: Duration = Duration::from_mins(5);

/// Default idle duration before unloading the embedding model from memory (60 seconds, §4.5).
pub const DEFAULT_VECTOR_IDLE_UNLOAD: Duration = Duration::from_secs(60);

/// Default initial pause duration after a global embedding failure (1 minute, §4.5).
pub const DEFAULT_VECTOR_RETRY_INITIAL: Duration = Duration::from_mins(1);

/// Default maximum pause duration after repeated global embedding failures (1 hour, §4.5).
pub const DEFAULT_VECTOR_RETRY_MAX: Duration = Duration::from_hours(1);

/// Default target token budget per background embedding batch (~1000 tokens, §4.5).
pub const DEFAULT_VECTOR_BATCH_TOKEN_BUDGET: usize = 1_000;

/// Default deadline for one background embedding batch.
pub const DEFAULT_VECTOR_BATCH_DEADLINE: Duration = Duration::from_secs(60);

/// Default maximum time a recall query waits (queueing + model load + embedding) before falling
/// back to keyword-only search (1.5 seconds, §4.6).
pub const DEFAULT_VECTOR_QUERY_TIMEOUT: Duration = Duration::from_millis(1_500);

/// Default idle duration before unloading the embedding model after a query has used it (10 minutes, §4.6).
pub const DEFAULT_VECTOR_QUERY_IDLE_UNLOAD: Duration = Duration::from_mins(10);

/// Default initial backoff after a query-side embedding error (1 minute, §4.6).
pub const DEFAULT_VECTOR_QUERY_RETRY_INITIAL: Duration = Duration::from_mins(1);

/// Default maximum backoff after repeated query-side embedding errors (1 hour, §4.6).
pub const DEFAULT_VECTOR_QUERY_RETRY_MAX: Duration = Duration::from_hours(1);

/// Default rest between remote HTTP embedding requests (200 ms, §4.7).
pub const DEFAULT_VECTOR_REMOTE_REST: Duration = Duration::from_millis(200);

/// Default initial backoff when a reflection engine pauses (10 minutes, §10.5).
pub const DEFAULT_REFLECT_RETRY_INITIAL: Duration = Duration::from_mins(10);

/// Default maximum backoff when a reflection engine pauses (6 hours, §10.5).
pub const DEFAULT_REFLECT_RETRY_MAX: Duration = Duration::from_hours(6);

/// Default per-call timeout for a reflection engine invocation (180 seconds, §10.4).
pub const DEFAULT_REFLECT_CALL_TIMEOUT: Duration = siltbed_reflect::process::MAX_RUN_DURATION;

/// Factory constructing an [`Embedder`] for an enabled built-in model.
pub type EmbedderFactory =
    Arc<dyn Fn(&Path, &'static BuiltinModel) -> Arc<dyn Embedder> + Send + Sync>;

/// Default embedder factory creating lazy [`LocalEmbedder`] instances.
pub fn default_embedder_factory() -> EmbedderFactory {
    Arc::new(|models_dir, model| Arc::new(LocalEmbedder::new(models_dir, model)))
}

/// Factory constructing a [`ReflectEngine`] for a validated [`ReflectEngineConfig`] (§10.4).
pub type ReflectEngineFactory =
    Arc<dyn Fn(&ReflectEngineConfig, &ReflectRuntimePaths) -> Arc<dyn ReflectEngine> + Send + Sync>;

/// Default reflection engine factory creating [`ConfiguredReflectEngine`] instances.
pub fn default_reflect_engine_factory() -> ReflectEngineFactory {
    Arc::new(|cfg, runtime| Arc::new(ConfiguredReflectEngine::new(cfg.clone(), runtime.clone())))
}

/// Runtime configuration for [`crate::BoundDaemon`].
#[derive(Clone)]
pub struct DaemonConfig {
    pub paths: SiltbedPaths,
    /// The user's home directory, ignored as a project `cwd` (§3.13).
    pub home: Option<PathBuf>,
    pub homes: VendorHomes,
    pub clock: Clock,
    pub sweep_interval: Duration,
    pub backup_initial_delay: Duration,
    pub backup_check_interval: Duration,
    pub backup_min_age_ms: i64,
    pub shutdown_grace: Duration,
    pub index_retry_initial: Duration,
    pub index_retry_max: Duration,
    pub embedder_factory: EmbedderFactory,
    pub vector_min_pending: usize,
    pub vector_max_wait: Duration,
    pub vector_idle_unload: Duration,
    pub vector_retry_initial: Duration,
    pub vector_retry_max: Duration,
    pub vector_batch_token_budget: usize,
    pub vector_batch_deadline: Duration,
    pub vector_remote_rest: Duration,
    pub vector_query_timeout: Duration,
    pub vector_query_idle_unload: Duration,
    pub vector_query_retry_initial: Duration,
    pub vector_query_retry_max: Duration,
    pub reflect_engine_factory: ReflectEngineFactory,
    pub reflect_probe_local_agents: bool,
    pub reflect_quiet_ms: i64,
    pub reflect_retry_initial: Duration,
    pub reflect_retry_max: Duration,
    pub reflect_call_timeout: Duration,
}

impl DaemonConfig {
    /// Create a daemon configuration with no vendor home scanning by default.
    ///
    /// Call [`Self::from_home`] to populate vendor roots from a home directory.
    pub fn new(paths: SiltbedPaths) -> Self {
        Self {
            paths,
            home: None,
            homes: VendorHomes::default(),
            clock: system_clock(),
            sweep_interval: DEFAULT_SWEEP_INTERVAL,
            backup_initial_delay: DEFAULT_BACKUP_INITIAL_DELAY,
            backup_check_interval: DEFAULT_BACKUP_CHECK_INTERVAL,
            backup_min_age_ms: DEFAULT_BACKUP_MIN_AGE_MS,
            shutdown_grace: DEFAULT_SHUTDOWN_GRACE,
            index_retry_initial: DEFAULT_INDEX_RETRY_INITIAL,
            index_retry_max: DEFAULT_INDEX_RETRY_MAX,
            embedder_factory: default_embedder_factory(),
            vector_min_pending: DEFAULT_VECTOR_MIN_PENDING,
            vector_max_wait: DEFAULT_VECTOR_MAX_WAIT,
            vector_idle_unload: DEFAULT_VECTOR_IDLE_UNLOAD,
            vector_retry_initial: DEFAULT_VECTOR_RETRY_INITIAL,
            vector_retry_max: DEFAULT_VECTOR_RETRY_MAX,
            vector_batch_token_budget: DEFAULT_VECTOR_BATCH_TOKEN_BUDGET,
            vector_batch_deadline: DEFAULT_VECTOR_BATCH_DEADLINE,
            vector_remote_rest: DEFAULT_VECTOR_REMOTE_REST,
            vector_query_timeout: DEFAULT_VECTOR_QUERY_TIMEOUT,
            vector_query_idle_unload: DEFAULT_VECTOR_QUERY_IDLE_UNLOAD,
            vector_query_retry_initial: DEFAULT_VECTOR_QUERY_RETRY_INITIAL,
            vector_query_retry_max: DEFAULT_VECTOR_QUERY_RETRY_MAX,
            reflect_engine_factory: default_reflect_engine_factory(),
            reflect_probe_local_agents: true,
            reflect_quiet_ms: REFLECT_QUIET_MS,
            reflect_retry_initial: DEFAULT_REFLECT_RETRY_INITIAL,
            reflect_retry_max: DEFAULT_REFLECT_RETRY_MAX,
            reflect_call_timeout: DEFAULT_REFLECT_CALL_TIMEOUT,
        }
    }

    /// Create a daemon configuration whose vendor roots live under `home` (§3.14).
    pub fn from_home(paths: SiltbedPaths, home: Option<PathBuf>) -> Self {
        let homes = vendor_homes_from_home(home.as_deref());
        Self {
            home,
            homes,
            ..Self::new(paths)
        }
    }

    #[must_use]
    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    #[must_use]
    pub fn with_homes(mut self, homes: VendorHomes) -> Self {
        self.homes = homes;
        self
    }

    #[must_use]
    pub fn with_home(mut self, home: Option<PathBuf>) -> Self {
        self.home = home;
        self
    }

    #[must_use]
    pub fn with_shutdown_grace(mut self, grace: Duration) -> Self {
        self.shutdown_grace = grace;
        self
    }

    #[must_use]
    pub fn with_embedder_factory(mut self, factory: EmbedderFactory) -> Self {
        self.embedder_factory = factory;
        self
    }

    #[must_use]
    pub fn with_vector_min_pending(mut self, min_pending: usize) -> Self {
        self.vector_min_pending = min_pending;
        self
    }

    #[must_use]
    pub fn with_vector_max_wait(mut self, max_wait: Duration) -> Self {
        self.vector_max_wait = max_wait;
        self
    }

    #[must_use]
    pub fn with_vector_idle_unload(mut self, idle_unload: Duration) -> Self {
        self.vector_idle_unload = idle_unload;
        self
    }

    #[must_use]
    pub fn with_vector_retry_bounds(mut self, initial: Duration, max: Duration) -> Self {
        self.vector_retry_initial = initial;
        self.vector_retry_max = max.max(initial);
        self
    }

    #[must_use]
    pub fn with_vector_batch_token_budget(mut self, budget: usize) -> Self {
        self.vector_batch_token_budget = budget;
        self
    }

    #[must_use]
    pub fn with_vector_batch_deadline(mut self, deadline: Duration) -> Self {
        self.vector_batch_deadline = deadline;
        self
    }

    #[must_use]
    pub fn with_vector_remote_rest(mut self, rest: Duration) -> Self {
        self.vector_remote_rest = rest;
        self
    }

    #[must_use]
    pub fn with_vector_query_timeout(mut self, timeout: Duration) -> Self {
        self.vector_query_timeout = timeout;
        self
    }

    #[must_use]
    pub fn with_vector_query_idle_unload(mut self, idle_unload: Duration) -> Self {
        self.vector_query_idle_unload = idle_unload;
        self
    }

    #[must_use]
    pub fn with_vector_query_retry_bounds(mut self, initial: Duration, max: Duration) -> Self {
        self.vector_query_retry_initial = initial;
        self.vector_query_retry_max = max.max(initial);
        self
    }

    #[must_use]
    pub fn with_reflect_engine_factory(mut self, factory: ReflectEngineFactory) -> Self {
        self.reflect_engine_factory = factory;
        self.reflect_probe_local_agents = false;
        self
    }

    #[must_use]
    pub fn with_reflect_probe_local_agents(mut self, enabled: bool) -> Self {
        self.reflect_probe_local_agents = enabled;
        self
    }

    #[must_use]
    pub fn with_reflect_quiet_ms(mut self, quiet_ms: i64) -> Self {
        self.reflect_quiet_ms = quiet_ms;
        self
    }

    #[must_use]
    pub fn with_reflect_retry_bounds(mut self, initial: Duration, max: Duration) -> Self {
        self.reflect_retry_initial = initial;
        self.reflect_retry_max = max.max(initial);
        self
    }

    #[must_use]
    pub fn with_reflect_call_timeout(mut self, timeout: Duration) -> Self {
        self.reflect_call_timeout = timeout;
        self
    }

    pub fn now_ms(&self) -> i64 {
        (self.clock)()
    }
}

/// Resolve the standard Phase 1A vendor directories beneath `home` (§3.14, §8.1).
pub fn vendor_homes_from_home(home: Option<&Path>) -> VendorHomes {
    home.map(VendorHomes::from_home).unwrap_or_default()
}
