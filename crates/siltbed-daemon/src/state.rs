//! Shared daemon application state passed to Axum route handlers (§3.13, §3.14).

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use siltbed_adapters::VendorHomes;
use siltbed_core::api::agent::{AgentContext, CallerIdentity};
use siltbed_core::api::human::AccessPolicy;
use siltbed_core::api::limits::MAX_CONTEXT_FIELD_BYTES;
use siltbed_core::model::AgentAccessMode;
use siltbed_core::paths::SiltbedPaths;
use siltbed_store::{ProjectIdentity, T3Reader};
use tokio::sync::Notify;

use crate::clock::Clock;
use crate::collect::CollectorHandle;
use crate::cwd::project_cwd;
use crate::error::HttpError;
use crate::index_thread::IndexHandle;
use crate::maintenance::Maintenance;
use crate::readers::{ReadError, ReaderPool};
use crate::reflect_thread::ReflectHandle;
use crate::vector_thread::VectorHandle;
use crate::writer::WriterHandle;

/// Maximum time `recall` waits for the index to catch up to the last API write (§3.14).
pub(crate) const RECALL_INDEX_WAIT_TIMEOUT: Duration = Duration::from_millis(500);

/// Resolved local session and workspace hints derived from [`AgentContext`].
#[derive(Debug, Default)]
pub(crate) struct ResolvedAgentContext {
    pub(crate) native_session_id: Option<String>,
    pub(crate) identity: ProjectIdentity,
    pub(crate) has_git_info: bool,
}

/// In-memory mirror of `access_policy` updated only on the writer thread right after
/// committing to `store.db` (§3.5). Never held across `.await` or nested with any other lock.
#[derive(Debug)]
pub(crate) struct AccessPolicyCell {
    inner: RwLock<AccessPolicy>,
}

impl AccessPolicyCell {
    pub(crate) fn new(policy: AccessPolicy) -> Self {
        Self {
            inner: RwLock::new(policy),
        }
    }

    pub(crate) fn get(&self) -> AccessPolicy {
        *self.inner.read().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn agent_mode(&self) -> AgentAccessMode {
        self.get().agent_mode
    }

    pub(crate) fn set(&self, policy: AccessPolicy) {
        *self.inner.write().unwrap_or_else(PoisonError::into_inner) = policy;
    }
}

/// Deterministic test synchronization gates allowing daemon unit tests to prove policy switches
/// occurred mid-flight during `recall`, `open`, or `remember` without relying on sleeps.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct InFlightTestGate {
    inner: std::sync::Mutex<Option<InFlightBarrier>>,
}

#[cfg(test)]
struct InFlightBarrier {
    route: &'static str,
    entered: tokio::sync::oneshot::Sender<()>,
    release: tokio::sync::oneshot::Receiver<()>,
}

#[cfg(test)]
impl InFlightTestGate {
    pub(crate) fn arm(
        &self,
        route: &'static str,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        *self.inner.lock().unwrap_or_else(PoisonError::into_inner) = Some(InFlightBarrier {
            route,
            entered: entered_tx,
            release: release_rx,
        });
        (entered_rx, release_tx)
    }

    pub(crate) async fn pause_if_armed(&self, route: &'static str) {
        let barrier = {
            let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            if guard.as_ref().is_some_and(|b| b.route == route) {
                guard.take()
            } else {
                None
            }
        };
        if let Some(b) = barrier {
            let _ = b.entered.send(());
            let _ = b.release.await;
        }
    }
}

#[derive(Clone)]
pub(crate) struct AppState {
    pub(crate) paths: SiltbedPaths,
    pub(crate) home: Option<PathBuf>,
    pub(crate) homes: VendorHomes,
    pub(crate) clock: Clock,
    pub(crate) sqlite_version: Arc<String>,
    pub(crate) store_schema_version: u32,
    pub(crate) pid: u32,
    pub(crate) access_policy: Arc<AccessPolicyCell>,
    pub(crate) writer: WriterHandle,
    pub(crate) index: IndexHandle,
    pub(crate) vectors: VectorHandle,
    pub(crate) reflect: ReflectHandle,
    pub(crate) readers: ReaderPool,
    pub(crate) collector: CollectorHandle,
    pub(crate) maintenance: Maintenance,
    pub(crate) shutdown_notify: Arc<Notify>,
    pub(crate) shutting_down: Arc<AtomicBool>,
    pub(crate) last_api_write_seq: Arc<AtomicI64>,
    #[cfg(test)]
    pub(crate) test_gate: Arc<InFlightTestGate>,
}

impl AppState {
    pub(crate) fn now_ms(&self) -> i64 {
        (self.clock)()
    }

    pub(crate) fn access_policy(&self) -> AccessPolicy {
        self.access_policy.get()
    }

    pub(crate) fn agent_access_mode(&self) -> AgentAccessMode {
        self.access_policy.agent_mode()
    }

    pub(crate) fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::Acquire)
    }

    pub(crate) fn mark_shutting_down(&self) {
        self.shutting_down.store(true, Ordering::Release);
    }

    pub(crate) fn trigger_shutdown(&self) {
        self.mark_shutting_down();
        self.shutdown_notify.notify_waiters();
    }

    pub(crate) fn record_api_write_seq(&self, seq: i64) {
        if seq > 0 {
            self.last_api_write_seq.fetch_max(seq, Ordering::AcqRel);
        }
    }

    pub(crate) fn last_api_write_seq(&self) -> i64 {
        self.last_api_write_seq.load(Ordering::Acquire)
    }

    pub(crate) fn map_read_error(&self, err: ReadError) -> HttpError {
        match err {
            ReadError::IndexNotReady => {
                self.index.request_reopen();
                HttpError::index_not_ready()
            }
            ReadError::Store(store_err) => {
                if let Some(reason) = store_err.corruption() {
                    self.writer.halt(reason);
                }
                HttpError::from_store(&store_err)
            }
            ReadError::TaskFailed => HttpError::internal(),
        }
    }

    /// Validate `AgentContext` field bounds, apply `project_cwd`, and resolve `native_session_id`
    /// from `t3_thread_id` via T3's read-only database when `native_session_id` is absent (§3.14).
    pub(crate) async fn resolve_agent_context(
        &self,
        ctx: &AgentContext,
    ) -> Result<ResolvedAgentContext, HttpError> {
        validate_context_fields(ctx)?;

        let (native_session_id, t3_workspace) = if ctx.native_session_id.is_some() {
            (ctx.native_session_id.clone(), None)
        } else if let Some(thread_id) = ctx.t3_thread_id.as_deref().filter(|s| !s.is_empty()) {
            self.lookup_t3_session(&ctx.provider, thread_id).await
        } else {
            (None, None)
        };

        let canonical_home = self
            .home
            .as_deref()
            .and_then(|h| std::fs::canonicalize(h).ok());
        let cwd = project_cwd(ctx.cwd.as_deref(), self.home.as_deref())
            .and_then(|c| project_cwd(Some(c), canonical_home.as_deref()))
            .map(str::to_owned);
        let git_remote = ctx.git_remote.clone();
        let git_common_dir = ctx.git_common_dir.clone();
        let has_git_info = git_remote.as_deref().is_some_and(|s| !s.is_empty())
            || git_common_dir.as_deref().is_some_and(|s| !s.is_empty());

        Ok(ResolvedAgentContext {
            native_session_id,
            identity: ProjectIdentity {
                name: None,
                git_remote,
                git_common_dir,
                t3_workspace,
                cwd,
            },
            has_git_info,
        })
    }

    /// Validate an optional [`CallerIdentity`] and filter home-directory `cwd` hints identically
    /// to [`Self::resolve_agent_context`] (§4.7).
    pub(crate) fn resolve_caller_identity(
        &self,
        caller: Option<&CallerIdentity>,
    ) -> Result<Option<ProjectIdentity>, HttpError> {
        let Some(caller) = caller else {
            return Ok(None);
        };
        validate_caller_fields(caller)?;
        let canonical_home = self
            .home
            .as_deref()
            .and_then(|h| std::fs::canonicalize(h).ok());
        let cwd = project_cwd(caller.cwd.as_deref(), self.home.as_deref())
            .and_then(|c| project_cwd(Some(c), canonical_home.as_deref()))
            .map(str::to_owned);
        Ok(Some(ProjectIdentity {
            name: None,
            git_remote: caller.git_remote.clone(),
            git_common_dir: caller.git_common_dir.clone(),
            t3_workspace: None,
            cwd,
        }))
    }

    async fn lookup_t3_session(
        &self,
        provider: &str,
        thread_id: &str,
    ) -> (Option<String>, Option<String>) {
        let Some(t3_home) = self.homes.t3.clone() else {
            return (None, None);
        };
        let provider = provider.to_string();
        let thread_id = thread_id.to_string();

        tokio::task::spawn_blocking(move || {
            let db_path = t3_home.join("userdata").join("statev2.sqlite");
            let Ok(reader) = T3Reader::open(&db_path) else {
                return (None, None);
            };
            let Ok(sessions) = reader.sessions() else {
                return (None, None);
            };
            if sessions
                .unplaced_thread_ids
                .iter()
                .any(|id| id == &thread_id)
            {
                return (None, None);
            }
            let mut matches = sessions.sessions.iter().filter(|s| {
                s.provider == provider && s.thread_ids.iter().any(|id| id == &thread_id)
            });
            let Some(first) = matches.next() else {
                return (None, None);
            };
            if matches.next().is_some() {
                // Ambiguous mapping across multiple sessions -> treat as unknown (§3.14).
                return (None, None);
            }
            (
                Some(first.native_session_id.clone()),
                first.workspace_root.as_deref().map(str::to_owned),
            )
        })
        .await
        .unwrap_or((None, None))
    }
}

fn validate_caller_fields(caller: &CallerIdentity) -> Result<(), HttpError> {
    for field in [
        caller.cwd.as_deref(),
        caller.git_remote.as_deref(),
        caller.git_common_dir.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        if field.len() > MAX_CONTEXT_FIELD_BYTES || field.contains('\0') {
            return Err(HttpError::bad_request("invalid caller field"));
        }
    }
    Ok(())
}

fn validate_context_fields(ctx: &AgentContext) -> Result<(), HttpError> {
    if ctx.provider.len() > MAX_CONTEXT_FIELD_BYTES || ctx.provider.contains('\0') {
        return Err(HttpError::bad_request("invalid context field"));
    }
    for field in [
        ctx.native_session_id.as_deref(),
        ctx.t3_thread_id.as_deref(),
        ctx.cwd.as_deref(),
        ctx.git_remote.as_deref(),
        ctx.git_common_dir.as_deref(),
        ctx.git_branch.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        if field.len() > MAX_CONTEXT_FIELD_BYTES || field.contains('\0') {
            return Err(HttpError::bad_request("invalid context field"));
        }
    }
    Ok(())
}
