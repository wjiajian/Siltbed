//! Configuration for `memoryd` (§3.13, §3.14).

use std::path::{Path, PathBuf};
use std::time::Duration;

use siltbed_adapters::VendorHomes;
use siltbed_core::paths::SiltbedPaths;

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

    pub fn now_ms(&self) -> i64 {
        (self.clock)()
    }
}

/// Resolve the standard Phase 1A vendor directories beneath `home` (§3.14).
pub fn vendor_homes_from_home(home: Option<&Path>) -> VendorHomes {
    match home {
        Some(dir) => VendorHomes {
            claude: Some(dir.join(".claude")),
            codex: Some(dir.join(".codex")),
            gemini: Some(dir.join(".gemini")),
            t3: Some(dir.join(".t3")),
        },
        None => VendorHomes::default(),
    }
}
