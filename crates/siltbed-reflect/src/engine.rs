//! Unified [`ReflectEngine`] interface for `claude-code`, `codex`, and `openai-compatible`
//! (`docs/REFLECT_PLAN.md` §2, §10.4, §10.8).

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use siltbed_core::paths::SiltbedPaths;

use crate::config::ReflectEngineConfig;
use crate::error::ReflectError;
use crate::probe::{ProgramFingerprint, ReflectVendorHomes};

struct StoppedSendingInner {
    fired: AtomicBool,
    callback: Box<dyn Fn() + Send + Sync>,
}

impl StoppedSendingInner {
    fn fire(&self) {
        if !self.fired.swap(true, Ordering::AcqRel) {
            (self.callback)();
        }
    }
}

impl Drop for StoppedSendingInner {
    fn drop(&mut self) {
        self.fire();
    }
}

/// Scoped RAII guard returned by [`ReflectCallControl::stopped_sending_guard`].
///
/// Calling [`Self::mark_stopped`] signals immediately (idempotently); otherwise dropping the
/// guard (on normal return, early error, or panic) signals automatically. Moving the guard into
/// an engine worker thread delays the signal until that thread closes its transport/exits or
/// calls [`Self::mark_stopped`].
pub struct StoppedSendingGuard {
    inner: Option<Arc<StoppedSendingInner>>,
}

impl StoppedSendingGuard {
    /// Signal that this call will no longer spawn processes, write stdin, or send/hold an HTTP
    /// connection. Safe to call multiple times; only the first signal runs the callback.
    pub fn mark_stopped(&mut self) {
        if let Some(inner) = self.inner.take() {
            inner.fire();
        }
    }
}

impl Drop for StoppedSendingGuard {
    fn drop(&mut self) {
        self.mark_stopped();
    }
}

/// Per-call control flags, verification inputs, and stopped-sending notifier passed to
/// [`ReflectEngine::complete_with_control`] (`docs/REFLECT_PLAN.md` §10.8).
#[derive(Clone, Default)]
pub struct ReflectCallControl {
    /// Cancelled when the caller wants the current model invocation to abort promptly.
    pub cancel: Arc<AtomicBool>,
    /// Expected executable file fingerprint for local CLI engines, verified right before `spawn`
    /// and again after `spawn` succeeds before writing a single byte to stdin (§10.8).
    pub expected_program: Option<ProgramFingerprint>,
    /// Optional separate cancellation flag for post-call leftover session verification (daemon
    /// shutdown or CLI exit only) so ordinary call cancellations (`revoke`, `reload`, `pause`,
    /// `purge`) still complete the leftover check (§10.8).
    pub leftover_cancel: Option<Arc<AtomicBool>>,
    stopped_sending: Option<Arc<StoppedSendingInner>>,
}

impl ReflectCallControl {
    pub fn new(cancel: Arc<AtomicBool>) -> Self {
        Self {
            cancel,
            expected_program: None,
            leftover_cancel: None,
            stopped_sending: None,
        }
    }

    #[must_use]
    pub fn with_expected_program(mut self, expected_program: Option<ProgramFingerprint>) -> Self {
        self.expected_program = expected_program;
        self
    }

    #[must_use]
    pub fn with_leftover_cancel(mut self, leftover_cancel: Option<Arc<AtomicBool>>) -> Self {
        self.leftover_cancel = leftover_cancel;
        self
    }

    /// Register a callback invoked at most once as soon as this call has stopped sending
    /// (subprocess exited/killed before leftover scan, or HTTP connection closed/thread exiting),
    /// and also on early return, error, or panic.
    #[must_use]
    pub fn with_on_stopped_sending(mut self, callback: impl Fn() + Send + Sync + 'static) -> Self {
        self.stopped_sending = Some(Arc::new(StoppedSendingInner {
            fired: AtomicBool::new(false),
            callback: Box::new(callback),
        }));
        self
    }

    /// Create a scoped RAII guard tied to this control's stopped-sending notifier.
    pub fn stopped_sending_guard(&self) -> StoppedSendingGuard {
        StoppedSendingGuard {
            inner: self.stopped_sending.as_ref().map(Arc::clone),
        }
    }

    /// Immediately signal that sending has stopped (idempotent).
    pub fn mark_stopped_sending(&self) {
        if let Some(ref inner) = self.stopped_sending {
            inner.fire();
        }
    }
}

/// Runtime directories used by [`ConfiguredReflectEngine`] without touching any database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReflectRuntimePaths {
    pub run_reflect_dir: PathBuf,
    pub secrets_dir: PathBuf,
    /// Vendor home roots scanned after local-agent invocations to verify no session file was left
    /// behind (`None` skips that vendor; never falls back to the real user home).
    pub vendor_homes: ReflectVendorHomes,
}

impl ReflectRuntimePaths {
    pub fn from_siltbed_paths(paths: &SiltbedPaths) -> Self {
        Self {
            run_reflect_dir: paths.run_dir().join("reflect"),
            secrets_dir: paths.secrets_dir(),
            vendor_homes: ReflectVendorHomes::default(),
        }
    }

    #[must_use]
    pub fn with_vendor_homes(mut self, vendor_homes: ReflectVendorHomes) -> Self {
        self.vendor_homes = vendor_homes;
        self
    }
}

/// Model-agnostic completion interface shared by local CLI agents and OpenAI-compatible HTTP
/// endpoints (§2, §10.4).
pub trait ReflectEngine: Send + Sync {
    /// Complete `prompt` expecting JSON conforming to `schema`, bounded by `deadline`.
    fn complete(
        &self,
        prompt: &str,
        schema: &serde_json::Value,
        deadline: Instant,
    ) -> Result<String, ReflectError> {
        let never_cancel = Arc::new(AtomicBool::new(false));
        self.complete_with_cancel(prompt, schema, deadline, &never_cancel)
    }

    /// Like [`Self::complete`], sharing `cancel` directly with any worker thread / subprocess so
    /// cancellation aborts promptly before connecting, before writing, and while waiting (§10.8).
    fn complete_with_cancel(
        &self,
        prompt: &str,
        schema: &serde_json::Value,
        deadline: Instant,
        cancel: &Arc<AtomicBool>,
    ) -> Result<String, ReflectError>;

    /// Like [`Self::complete_with_cancel`], passing [`ReflectCallControl`] (cancel flag, optional
    /// local program fingerprint, optional separate shutdown-only leftover scan cancel flag, and
    /// stopped-sending notifier, §10.8).
    fn complete_with_control(
        &self,
        prompt: &str,
        schema: &serde_json::Value,
        deadline: Instant,
        control: &ReflectCallControl,
    ) -> Result<String, ReflectError> {
        let _stop_guard = control.stopped_sending_guard();
        self.complete_with_cancel(prompt, schema, deadline, &control.cancel)
    }
}

/// Concrete [`ReflectEngine`] backed by a validated [`ReflectEngineConfig`].
#[derive(Debug, Clone)]
pub struct ConfiguredReflectEngine {
    config: ReflectEngineConfig,
    runtime: ReflectRuntimePaths,
}

impl ConfiguredReflectEngine {
    pub fn new(config: ReflectEngineConfig, runtime: ReflectRuntimePaths) -> Self {
        Self { config, runtime }
    }

    pub fn config(&self) -> &ReflectEngineConfig {
        &self.config
    }

    pub fn runtime(&self) -> &ReflectRuntimePaths {
        &self.runtime
    }
}

impl ReflectEngine for ConfiguredReflectEngine {
    fn complete_with_cancel(
        &self,
        prompt: &str,
        schema: &serde_json::Value,
        deadline: Instant,
        cancel: &Arc<AtomicBool>,
    ) -> Result<String, ReflectError> {
        let control = ReflectCallControl::new(Arc::clone(cancel));
        self.complete_with_control(prompt, schema, deadline, &control)
    }

    fn complete_with_control(
        &self,
        prompt: &str,
        schema: &serde_json::Value,
        deadline: Instant,
        control: &ReflectCallControl,
    ) -> Result<String, ReflectError> {
        match &self.config {
            ReflectEngineConfig::ClaudeCode(cfg) => crate::process::run_claude_code(
                cfg,
                &self.runtime.run_reflect_dir,
                self.runtime.vendor_homes.claude.as_deref(),
                prompt,
                schema,
                deadline,
                control,
            ),
            ReflectEngineConfig::Codex(cfg) => crate::process::run_codex(
                cfg,
                &self.runtime.run_reflect_dir,
                self.runtime.vendor_homes.codex.as_deref(),
                prompt,
                schema,
                deadline,
                control,
            ),
            ReflectEngineConfig::OpenAiCompatible(cfg) => crate::http::complete_openai_compatible(
                cfg,
                &self.runtime.secrets_dir,
                prompt,
                schema,
                deadline,
                control,
            ),
        }
    }
}
