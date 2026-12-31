//! Isolated subprocess runner for `<SILTBED_HOME>/bin/silt` (`docs/PHASE_3_PLAN.md` §17.4).
//!
//! Security invariants enforced here:
//! - This is the ONLY module in `siltbed-app` that spawns `silt` child processes.
//! - Only `<SILTBED_HOME>/bin/silt` is executed, with fixed subcommands (§17.1–§17.2), no shell,
//!   explicit `SILTBED_HOME`, and discarded stderr (`Stdio::null()`).
//! - Every mutating command (`use`, `off`, `add`, `download`) consumes an unforgeable permit
//!   ([`MutatePermit`], [`CriticalPermit`], or [`TightenPermit`]) by value so omitting presence
//!   verification is a compile-time error.
//! - User-supplied strings are passed via `--flag=value` or after `--` so leading hyphens can
//!   never become CLI flags; `base_url` containing `@`, `?`, or `#` is rejected before spawning.
//! - API keys are written exclusively to stdin (never argv, env, logs, or errors) and dropped
//!   immediately.
//! - Non-download commands enforce a 30-second timeout (configurable for tests) and 1 MiB stdout
//!   cap; timeout, oversized output, invalid UTF-8/JSON, or missing result lines kill & reap the
//!   child and map to `OutcomeUnknown` for mutating commands (never retried).
//! - Downloads are single-instance, backgrounded, cancel/reap cleanly on pause/shutdown/drop,
//!   and reload the daemon if the completed model is active in `config.toml`.

use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, PoisonError};
use std::time::{Duration, Instant};

use serde::Deserialize;
use siltbed_core::paths::{SILTBED_HOME_ENV, SiltbedPaths};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{oneshot, watch};

use crate::d3_types::{
    BuiltinModelFileStateView, BuiltinModelView, DaemonReloadStateView, EmbeddingConfigStateView,
    EmbeddingConfigSummaryView, InvalidEmbeddingProfileView, ModelDownloadStatusView,
    RemoteKeyStateView, RemoteProfileView, SecretInput,
};
use crate::error::{AppError, AppErrorKind, translate_error_code};
use crate::gate::{CriticalPermit, MutatePermit, TightenPermit};
use crate::sanitize::sanitize_for_display;
use crate::transport::{RpcTransport, installed_silt_binary};

/// Default timeout for non-download `silt` invocations (§17.4).
pub(crate) const DEFAULT_SILT_TIMEOUT: Duration = Duration::from_secs(30);
/// Hard cap on stdout bytes read from any single `silt` invocation (1 MiB, §17.4).
const MAX_SILT_STDOUT_BYTES: usize = 1024 * 1024;
/// Hard cap on a single JSON progress/result line during download (64 KiB).
const MAX_DOWNLOAD_LINE_BYTES: usize = 64 * 1024;

// ---------------------------------------------------------------------------
// Wire JSON structures emitted by `silt embedding … --json` (§17.1–§17.2)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RawListResult {
    pub(crate) config: RawConfigSummary,
    pub(crate) models: Vec<RawBuiltinModel>,
    pub(crate) remotes: Vec<RawRemoteProfile>,
    #[serde(default)]
    pub(crate) builtin_profiles: Vec<String>,
    #[serde(default)]
    pub(crate) invalid_profiles: Vec<RawInvalidProfile>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RawConfigSummary {
    pub(crate) state: String,
    #[serde(default)]
    pub(crate) reason: Option<String>,
    #[serde(default)]
    pub(crate) active_profile: Option<String>,
    #[serde(default)]
    pub(crate) active_model: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RawBuiltinModel {
    pub(crate) name: String,
    pub(crate) dimensions: usize,
    pub(crate) total_bytes: u64,
    pub(crate) downloaded_bytes: u64,
    pub(crate) state: String,
    pub(crate) in_use: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RawRemoteProfile {
    pub(crate) profile: String,
    pub(crate) base_url: String,
    pub(crate) host: String,
    pub(crate) model: String,
    pub(crate) dimensions: usize,
    pub(crate) min_similarity: f64,
    pub(crate) spec_id: String,
    pub(crate) key: String,
    pub(crate) in_use: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RawInvalidProfile {
    pub(crate) name: String,
    pub(crate) reason: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RawDaemonResult {
    pub(crate) daemon: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RawAddResult {
    pub(crate) remote: RawRemoteProfile,
}

#[derive(Debug, Clone)]
pub(crate) struct AddRemoteParams {
    pub(crate) profile_name: String,
    pub(crate) base_url: String,
    pub(crate) model: String,
    pub(crate) dimensions: usize,
    pub(crate) min_similarity: f64,
    pub(crate) replace: bool,
}

// ---------------------------------------------------------------------------
// Base URL validation before spawning `silt` (§17.4)
// ---------------------------------------------------------------------------

/// Normalized origin (`scheme`, lowercase `host`, effective `port`) parsed from a `base_url`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BaseUrlOrigin {
    pub(crate) scheme: &'static str,
    pub(crate) host: String,
    pub(crate) port: u16,
}

/// Validate `base_url` strictly in Rust BEFORE prompting or spawning `silt` (§17.4):
/// - Rejects `@`, `?`, `#`, whitespace, control chars, or `\` -> `invalid_base_url`.
/// - Requires `https://`, or `http://` strictly to `127.0.0.1`, `[::1]`, or `localhost`.
/// - Returns the normalized `(scheme, lowercase host, effective port)` origin.
pub(crate) fn parse_base_url_origin(raw: &str) -> Result<BaseUrlOrigin, &'static str> {
    if raw.is_empty()
        || raw
            .bytes()
            .any(|b| b <= 0x20 || b == 0x7f || matches!(b, b'@' | b'?' | b'#' | b'\\'))
    {
        return Err("invalid_base_url");
    }
    let Some((scheme_raw, rest)) = raw.split_once("://") else {
        return Err("invalid_base_url");
    };
    let (scheme, is_http, default_port) = if scheme_raw.eq_ignore_ascii_case("https") {
        ("https", false, 443u16)
    } else if scheme_raw.eq_ignore_ascii_case("http") {
        ("http", true, 80u16)
    } else {
        return Err("invalid_base_url");
    };

    let authority = match rest.find('/') {
        Some(idx) => &rest[..idx],
        None => rest,
    };
    if authority.is_empty() || authority.contains('@') {
        return Err("invalid_base_url");
    }

    let (host_lower, explicit_port) = if let Some(after_open) = authority.strip_prefix('[') {
        let Some((ipv6_inner, tail)) = after_open.split_once(']') else {
            return Err("invalid_base_url");
        };
        if ipv6_inner.is_empty()
            || !ipv6_inner
                .bytes()
                .all(|b| b.is_ascii_hexdigit() || b == b':' || b == b'.')
        {
            return Err("invalid_base_url");
        }
        let port = parse_optional_port(tail)?;
        (format!("[{}]", ipv6_inner.to_ascii_lowercase()), port)
    } else {
        let (host_raw, port_tail) = match authority.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (authority, None),
        };
        if host_raw.is_empty()
            || host_raw.starts_with('.')
            || host_raw.ends_with('.')
            || host_raw.contains("..")
            || !host_raw
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
        {
            return Err("invalid_base_url");
        }
        let port = match port_tail {
            None => None,
            Some(p) => parse_optional_port(&format!(":{p}"))?,
        };
        (host_raw.to_ascii_lowercase(), port)
    };

    if is_http && !matches!(host_lower.as_str(), "127.0.0.1" | "[::1]" | "localhost") {
        return Err("insecure_base_url");
    }
    Ok(BaseUrlOrigin {
        scheme,
        host: host_lower,
        port: explicit_port.unwrap_or(default_port),
    })
}

/// Validate `base_url` and extract its normalized lowercase hostname.
pub(crate) fn validate_base_url_and_extract_host(raw: &str) -> Result<String, &'static str> {
    parse_base_url_origin(raw).map(|o| o.host)
}

fn parse_optional_port(tail: &str) -> Result<Option<u16>, &'static str> {
    if tail.is_empty() {
        return Ok(None);
    }
    let Some(port_str) = tail.strip_prefix(':') else {
        return Err("invalid_base_url");
    };
    if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err("invalid_base_url");
    }
    let port: u16 = port_str.parse().map_err(|_| "invalid_base_url")?;
    if port == 0 {
        return Err("invalid_base_url");
    }
    Ok(Some(port))
}

// ---------------------------------------------------------------------------
// Conversion helpers from raw JSON -> sanitized UI view types
// ---------------------------------------------------------------------------

impl RawConfigSummary {
    pub(crate) fn into_view(self) -> Result<EmbeddingConfigSummaryView, AppError> {
        let state = match self.state.as_str() {
            "absent" => EmbeddingConfigStateView::Absent,
            "off" => EmbeddingConfigStateView::Off,
            "builtin" => EmbeddingConfigStateView::Builtin,
            "remote" => EmbeddingConfigStateView::Remote,
            "invalid" => EmbeddingConfigStateView::Invalid,
            "unreadable" => EmbeddingConfigStateView::Unreadable,
            _ => return Err(silt_read_error()),
        };
        let reason_message = self.reason.as_deref().map(translate_error_code);
        Ok(EmbeddingConfigSummaryView {
            state,
            reason: self.reason,
            reason_message,
            active_profile: self.active_profile.map(|s| sanitize_for_display(&s).text),
            active_model: self.active_model.map(|s| sanitize_for_display(&s).text),
        })
    }
}

impl RawBuiltinModel {
    pub(crate) fn into_view(self) -> Result<BuiltinModelView, AppError> {
        let state = match self.state.as_str() {
            "missing" => BuiltinModelFileStateView::Missing,
            "incomplete" => BuiltinModelFileStateView::Incomplete,
            "ready" => BuiltinModelFileStateView::Ready,
            _ => return Err(silt_read_error()),
        };
        Ok(BuiltinModelView {
            name: sanitize_for_display(&self.name).text,
            dimensions: self.dimensions,
            total_bytes: self.total_bytes,
            downloaded_bytes: self.downloaded_bytes,
            state,
            in_use: self.in_use,
        })
    }
}

impl RawRemoteProfile {
    pub(crate) fn into_view(self, consented: bool) -> Result<RemoteProfileView, AppError> {
        let key = match self.key.as_str() {
            "none" => RemoteKeyStateView::None,
            "ready" => RemoteKeyStateView::Ready,
            "missing" => RemoteKeyStateView::Missing,
            "unsafe" => RemoteKeyStateView::Unsafe,
            _ => return Err(silt_read_error()),
        };
        Ok(RemoteProfileView {
            profile: sanitize_for_display(&self.profile).text,
            base_url: sanitize_for_display(&self.base_url).text,
            host: sanitize_for_display(&self.host).text,
            model: sanitize_for_display(&self.model).text,
            dimensions: self.dimensions,
            min_similarity: self.min_similarity,
            spec_id: self.spec_id,
            key,
            in_use: self.in_use,
            consented,
        })
    }
}

impl RawInvalidProfile {
    pub(crate) fn into_view(self) -> InvalidEmbeddingProfileView {
        let reason_message = translate_error_code(&self.reason);
        InvalidEmbeddingProfileView {
            name: sanitize_for_display(&self.name).text,
            reason: self.reason,
            reason_message,
        }
    }
}

pub(crate) fn parse_daemon_reload_state(raw: &str) -> Result<DaemonReloadStateView, AppError> {
    match raw {
        "reloaded" => Ok(DaemonReloadStateView::Reloaded),
        "not_running" => Ok(DaemonReloadStateView::NotRunning),
        "outdated" => Ok(DaemonReloadStateView::Outdated),
        "failed" => Ok(DaemonReloadStateView::Failed),
        _ => Err(AppError::outcome_unknown()),
    }
}

fn silt_read_error() -> AppError {
    AppError::with_code(
        AppErrorKind::DaemonError,
        "silt_read_failed",
        translate_error_code("silt_read_failed"),
    )
}

// ---------------------------------------------------------------------------
// Single-instance background model download manager (§17.4)
// ---------------------------------------------------------------------------

struct ActiveDownload {
    id: u64,
    cancel_tx: Option<oneshot::Sender<()>>,
    done_rx: watch::Receiver<bool>,
    task: tokio::task::JoinHandle<()>,
}

struct DownloadState {
    next_id: u64,
    view: ModelDownloadStatusView,
    active: Option<ActiveDownload>,
}

struct DownloadManager {
    state: Arc<StdMutex<DownloadState>>,
}

impl DownloadManager {
    fn new() -> Self {
        Self {
            state: Arc::new(StdMutex::new(DownloadState {
                next_id: 0,
                view: ModelDownloadStatusView::Idle,
                active: None,
            })),
        }
    }

    fn status(&self) -> ModelDownloadStatusView {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .view
            .clone()
    }

    fn is_active(&self) -> bool {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(ref active) = guard.active
            && active.task.is_finished()
        {
            guard.active = None;
        }
        guard.active.is_some()
    }

    /// Wait for a download that is already `Completed` to finish its short follow-up work (the
    /// `list` probe and daemon reload), so the next download is not refused as `model_busy`.
    async fn wait_for_completed_follow_up(&self) {
        let done_rx = {
            let guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            match guard.active {
                Some(ref act)
                    if matches!(guard.view, ModelDownloadStatusView::Completed { .. }) =>
                {
                    act.done_rx.clone()
                }
                _ => return,
            }
        };
        let mut done_rx = done_rx;
        let _ = done_rx.wait_for(|&done| done).await;
    }

    fn abort_and_take_handle(&self) -> Option<tokio::task::JoinHandle<()>> {
        let active = {
            let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let active = guard.active.take();
            if active.is_some() && !matches!(guard.view, ModelDownloadStatusView::Completed { .. })
            {
                guard.view = ModelDownloadStatusView::Idle;
            }
            active
        };
        if let Some(mut act) = active {
            if let Some(tx) = act.cancel_tx.take() {
                let _ = tx.send(());
            }
            act.task.abort();
            Some(act.task)
        } else {
            None
        }
    }

    /// Abort any running download immediately without awaiting (used on Drop / sync exit).
    fn abort_now(&self) {
        let _ = self.abort_and_take_handle();
    }

    /// Cancel any running download and await full child kill + reap (§17.4).
    ///
    /// Keeps `guard.active` occupied until the task finishes cleanup so no concurrent
    /// `start_download` can start before the old subprocess has exited or have its state
    /// clobbered by the old task.
    async fn stop_and_wait(&self) -> ModelDownloadStatusView {
        let mut done_rx = {
            let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(ref mut act) = guard.active else {
                return guard.view.clone();
            };
            if let Some(tx) = act.cancel_tx.take() {
                let _ = tx.send(());
            }
            act.done_rx.clone()
        };
        let _ = done_rx.wait_for(|&done| done).await;
        self.status()
    }

    /// Cancel any running download with a hard overall deadline, falling back to task abort
    /// (whose `Child` drop triggers synchronous `SIGKILL` via `kill_on_drop(true)`).
    async fn shutdown_with_timeout(&self, timeout: Duration) {
        if tokio::time::timeout(timeout, self.stop_and_wait())
            .await
            .is_err()
            && let Some(handle) = self.abort_and_take_handle()
        {
            // Give the runtime a brief moment to poll and drop the aborted task so
            // `Child::drop` sends `SIGKILL` before the process exits.
            let _ = tokio::time::timeout(Duration::from_millis(300), handle).await;
        }
    }
}

fn update_download_view_if_current(
    state: &Arc<StdMutex<DownloadState>>,
    download_id: u64,
    view: ModelDownloadStatusView,
) {
    let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
    if guard.active.as_ref().is_some_and(|a| a.id == download_id) {
        guard.view = view;
    }
}

fn finish_download_if_current(
    state: &Arc<StdMutex<DownloadState>>,
    download_id: u64,
    view: ModelDownloadStatusView,
) {
    let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
    if guard.active.as_ref().is_some_and(|a| a.id == download_id) {
        guard.view = view;
        guard.active = None;
    }
}

struct DownloadDoneGuard {
    state: Arc<StdMutex<DownloadState>>,
    id: u64,
    done_tx: watch::Sender<bool>,
}

impl Drop for DownloadDoneGuard {
    fn drop(&mut self) {
        {
            let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if guard.active.as_ref().is_some_and(|a| a.id == self.id) {
                guard.active = None;
            }
        }
        let _ = self.done_tx.send(true);
    }
}

impl Drop for DownloadManager {
    fn drop(&mut self) {
        self.abort_now();
    }
}

// ---------------------------------------------------------------------------
// SiltRunner (§17.4)
// ---------------------------------------------------------------------------

pub(crate) struct SiltRunner {
    paths: SiltbedPaths,
    command_timeout: Duration,
    downloads: DownloadManager,
    purge_in_progress: Arc<AtomicBool>,
}

impl SiltRunner {
    pub(crate) fn new(
        paths: SiltbedPaths,
        command_timeout: Option<Duration>,
        purge_in_progress: Arc<AtomicBool>,
    ) -> Self {
        Self {
            paths,
            command_timeout: command_timeout.unwrap_or(DEFAULT_SILT_TIMEOUT),
            downloads: DownloadManager::new(),
            purge_in_progress,
        }
    }

    fn ensure_no_purge_in_progress(&self) -> Result<(), AppError> {
        if self.purge_in_progress.load(Ordering::SeqCst) {
            Err(AppError::purge_in_progress())
        } else {
            Ok(())
        }
    }

    fn build_command(&self, args: &[&str], with_stdin: bool) -> Result<Command, AppError> {
        let bin = installed_silt_binary(&self.paths).ok_or_else(AppError::not_installed)?;
        let mut cmd = Command::new(bin);
        cmd.args(args)
            .env(SILTBED_HOME_ENV, self.paths.root())
            .stdin(if with_stdin {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        Ok(cmd)
    }

    // -----------------------------------------------------------------------
    // Read-only `silt embedding list --json`
    // -----------------------------------------------------------------------

    pub(crate) async fn list(&self) -> Result<RawListResult, AppError> {
        self.run_json_command(&["embedding", "list", "--json"], None, false)
            .await
    }

    // -----------------------------------------------------------------------
    // Permit-gated mutating commands (omitting verification fails to compile!)
    // -----------------------------------------------------------------------

    pub(crate) async fn use_builtin(
        &self,
        _permit: MutatePermit,
        model_name: &str,
    ) -> Result<DaemonReloadStateView, AppError> {
        self.ensure_no_purge_in_progress()?;
        let res: RawDaemonResult = self
            .run_json_command(
                &["embedding", "use", "--json", "--", model_name],
                None,
                true,
            )
            .await?;
        parse_daemon_reload_state(&res.daemon)
    }

    pub(crate) async fn use_remote(
        &self,
        _permit: CriticalPermit,
        profile_name: &str,
        expect_spec: &str,
        expect_consent_revision: i64,
    ) -> Result<DaemonReloadStateView, AppError> {
        self.ensure_no_purge_in_progress()?;
        let expect_flag = format!("--expect-spec={expect_spec}");
        let rev_flag = format!("--expect-consent-revision={expect_consent_revision}");
        let res: RawDaemonResult = self
            .run_json_command(
                &[
                    "embedding",
                    "use",
                    "--json",
                    &expect_flag,
                    &rev_flag,
                    "--",
                    profile_name,
                ],
                None,
                true,
            )
            .await?;
        parse_daemon_reload_state(&res.daemon)
    }

    pub(crate) async fn off(
        &self,
        _permit: TightenPermit,
    ) -> Result<DaemonReloadStateView, AppError> {
        let res: RawDaemonResult = self
            .run_json_command(&["embedding", "off", "--json"], None, true)
            .await?;
        parse_daemon_reload_state(&res.daemon)
    }

    pub(crate) async fn add_remote(
        &self,
        _permit: CriticalPermit,
        params: &AddRemoteParams,
        api_key: Option<SecretInput>,
    ) -> Result<RawRemoteProfile, AppError> {
        self.ensure_no_purge_in_progress()?;
        // Defense-in-depth: never spawn `silt` with `@`, `?`, or `#` in base_url (§17.4).
        if let Err(code) = validate_base_url_and_extract_host(&params.base_url) {
            return Err(AppError::invalid_request_code(code));
        }
        let base_url_arg = format!("--base-url={}", params.base_url);
        let model_arg = format!("--model={}", params.model);
        let dims_arg = format!("--dimensions={}", params.dimensions);
        let sim_arg = format!("--min-similarity={}", params.min_similarity);

        let mut args: Vec<&str> = vec![
            "embedding",
            "add",
            &base_url_arg,
            &model_arg,
            &dims_arg,
            &sim_arg,
            "--json",
        ];
        if api_key.is_some() {
            args.push("--key-stdin");
        }
        if params.replace {
            args.push("--replace");
        }
        args.push("--");
        args.push(&params.profile_name);

        let res: RawAddResult = self.run_json_command(&args, api_key, true).await?;
        Ok(res.remote)
    }

    // -----------------------------------------------------------------------
    // Background download management (§17.4)
    // -----------------------------------------------------------------------

    pub(crate) fn download_status(&self) -> ModelDownloadStatusView {
        self.downloads.status()
    }

    pub(crate) async fn wait_for_completed_download_follow_up(&self) {
        self.downloads.wait_for_completed_follow_up().await;
    }

    pub(crate) fn is_download_active(&self) -> bool {
        self.downloads.is_active()
    }

    pub(crate) fn start_download(
        &self,
        _permit: MutatePermit,
        model_name: String,
        initial_done: u64,
        total_bytes: u64,
        transport: Arc<RpcTransport>,
    ) -> Result<ModelDownloadStatusView, AppError> {
        self.ensure_no_purge_in_progress()?;
        let mut guard = self
            .downloads
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(ref active) = guard.active
            && !active.task.is_finished()
        {
            return Err(AppError::from_silt_code("model_busy"));
        }

        let mut cmd = self.build_command(
            &["embedding", "download", "--json", "--", &model_name],
            false,
        )?;
        let child = cmd.spawn().map_err(|_| AppError::outcome_unknown())?;

        let (cancel_tx, cancel_rx) = oneshot::channel::<()>();
        let (done_tx, done_rx) = watch::channel(false);
        guard.next_id = guard.next_id.wrapping_add(1);
        let download_id = guard.next_id;

        let state_arc = Arc::clone(&self.downloads.state);
        let paths = self.paths.clone();
        let command_timeout = self.command_timeout;
        let model_for_task = model_name.clone();

        let initial_view = ModelDownloadStatusView::Downloading {
            model: model_name,
            downloaded_bytes: initial_done,
            total_bytes,
        };
        guard.view = initial_view.clone();

        let task = tokio::spawn(async move {
            run_download_task(
                download_id,
                child,
                model_for_task,
                total_bytes,
                cancel_rx,
                done_tx,
                state_arc,
                paths,
                command_timeout,
                transport,
            )
            .await;
        });

        guard.active = Some(ActiveDownload {
            id: download_id,
            cancel_tx: Some(cancel_tx),
            done_rx,
            task,
        });
        Ok(initial_view)
    }

    pub(crate) async fn pause_download(&self, _permit: TightenPermit) -> ModelDownloadStatusView {
        self.downloads.stop_and_wait().await
    }

    pub(crate) async fn shutdown_downloads(&self) {
        let _ = self.downloads.stop_and_wait().await;
    }

    pub(crate) async fn shutdown_downloads_with_timeout(&self, timeout: Duration) {
        self.downloads.shutdown_with_timeout(timeout).await;
    }

    pub(crate) fn abort_downloads_now(&self) {
        self.downloads.abort_now();
    }

    // -----------------------------------------------------------------------
    // Core bounded JSON command runner
    // -----------------------------------------------------------------------

    #[allow(clippy::too_many_lines)]
    async fn run_json_command<T: for<'de> Deserialize<'de>>(
        &self,
        args: &[&str],
        stdin_secret: Option<SecretInput>,
        mutating: bool,
    ) -> Result<T, AppError> {
        let mut cmd = self.build_command(args, stdin_secret.is_some())?;
        let mut child = cmd.spawn().map_err(|_| {
            if mutating {
                AppError::daemon_unavailable()
            } else {
                silt_read_error()
            }
        })?;

        let started = Instant::now();
        let unexpected_err = || {
            if mutating {
                AppError::outcome_unknown()
            } else {
                silt_read_error()
            }
        };

        // Write optional API key exclusively via stdin without copying into an unzeroed String,
        // then drop/zero `SecretInput` immediately (§17.4).
        if let Some(secret) = stdin_secret {
            let write_res = async {
                if let Some(mut stdin) = child.stdin.take() {
                    let res = match stdin.write_all(secret.as_str().as_bytes()).await {
                        Ok(()) => stdin.write_all(b"\n").await,
                        Err(err) => Err(err),
                    };
                    let _ = stdin.flush().await;
                    drop(stdin);
                    res
                } else {
                    Ok(())
                }
            };
            let remaining = self.command_timeout.saturating_sub(started.elapsed());
            let timed = tokio::time::timeout(remaining, write_res).await;
            drop(secret);
            if timed.is_err() {
                kill_and_reap(&mut child).await;
                return Err(unexpected_err());
            }
        }

        let Some(stdout) = child.stdout.take() else {
            kill_and_reap(&mut child).await;
            return Err(unexpected_err());
        };

        let mut buf = Vec::new();
        let read_fut = async {
            let mut limited = stdout.take((MAX_SILT_STDOUT_BYTES + 1) as u64);
            limited.read_to_end(&mut buf).await
        };
        let remaining = self.command_timeout.saturating_sub(started.elapsed());
        let Ok(read_res) = tokio::time::timeout(remaining, read_fut).await else {
            kill_and_reap(&mut child).await;
            return Err(unexpected_err());
        };
        if read_res.is_err() || buf.len() > MAX_SILT_STDOUT_BYTES {
            kill_and_reap(&mut child).await;
            return Err(unexpected_err());
        }

        let remaining = self.command_timeout.saturating_sub(started.elapsed());
        let Ok(wait_res) = tokio::time::timeout(remaining, child.wait()).await else {
            kill_and_reap(&mut child).await;
            return Err(unexpected_err());
        };
        let Ok(status) = wait_res else {
            return Err(unexpected_err());
        };

        let Ok(stdout_text) = String::from_utf8(buf) else {
            return Err(unexpected_err());
        };

        parse_silt_json_output(&stdout_text, status.code(), mutating)
    }
}

async fn kill_and_reap(child: &mut Child) {
    let _ = child.kill().await;
    let _ = child.wait().await;
}

fn parse_silt_json_output<T: for<'de> Deserialize<'de>>(
    stdout_text: &str,
    exit_code: Option<i32>,
    mutating: bool,
) -> Result<T, AppError> {
    let unexpected = || {
        if mutating {
            AppError::outcome_unknown()
        } else {
            silt_read_error()
        }
    };

    let mut parsed_lines: Vec<serde_json::Value> = Vec::new();
    let mut all_lines_valid_json = true;
    for raw_line in stdout_text.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match serde_json::from_str::<serde_json::Value>(trimmed) {
            Ok(val) if val.is_object() => parsed_lines.push(val),
            _ => {
                all_lines_valid_json = false;
                break;
            }
        }
    }

    // Old `silt` that does not understand `--json` / `add` / `--expect-spec` exits with code 2
    // and emits no JSON on stdout (§17.4).
    if exit_code == Some(2) && parsed_lines.is_empty() {
        return Err(AppError::silt_outdated());
    }

    if !all_lines_valid_json {
        return Err(unexpected());
    }
    let Some(last) = parsed_lines.pop() else {
        return Err(unexpected());
    };

    let kind = last.get("type").and_then(serde_json::Value::as_str);
    match kind {
        Some("error") => {
            let Some(code) = last
                .get("code")
                .and_then(serde_json::Value::as_str)
                .filter(|c| !c.is_empty())
            else {
                return Err(unexpected());
            };
            Err(AppError::from_silt_code(code))
        }
        Some("result") => {
            if exit_code != Some(0) || last.get("ok") != Some(&serde_json::Value::Bool(true)) {
                return Err(unexpected());
            }
            serde_json::from_value(last).map_err(|_| unexpected())
        }
        _ => Err(unexpected()),
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
async fn run_download_task(
    download_id: u64,
    mut child: Child,
    model_name: String,
    fallback_total_bytes: u64,
    mut cancel_rx: oneshot::Receiver<()>,
    done_tx: watch::Sender<bool>,
    state: Arc<StdMutex<DownloadState>>,
    paths: SiltbedPaths,
    list_timeout: Duration,
    transport: Arc<RpcTransport>,
) {
    let _done_guard = DownloadDoneGuard {
        state: Arc::clone(&state),
        id: download_id,
        done_tx,
    };

    let Some(stdout) = child.stdout.take() else {
        kill_and_reap(&mut child).await;
        set_download_failed(&state, download_id, model_name, "download_failed");
        return;
    };

    let mut reader = BufReader::new(stdout);
    let mut line_buf = Vec::new();
    let mut saw_any_json = false;
    let mut final_outcome: Option<Result<u64, String>> = None;

    // Downloads can stream progress lines for a long time; bound each individual line
    // (`MAX_DOWNLOAD_LINE_BYTES`) without capping cumulative progress bytes (§17.4).
    loop {
        line_buf.clear();
        let read_res = tokio::select! {
            biased;
            _ = &mut cancel_rx => {
                kill_and_reap(&mut child).await;
                finish_download_if_current(&state, download_id, ModelDownloadStatusView::Idle);
                return;
            }
            res = read_bounded_line(&mut reader, &mut line_buf, MAX_DOWNLOAD_LINE_BYTES) => res,
        };

        match read_res {
            Ok(Some(0)) => break,
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => {
                kill_and_reap(&mut child).await;
                set_download_failed(&state, download_id, model_name, "download_failed");
                return;
            }
        }

        let Ok(line_str) = std::str::from_utf8(&line_buf) else {
            kill_and_reap(&mut child).await;
            set_download_failed(&state, download_id, model_name, "download_failed");
            return;
        };
        let trimmed = line_str.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            kill_and_reap(&mut child).await;
            set_download_failed(&state, download_id, model_name, "download_failed");
            return;
        };
        if !val.is_object() {
            kill_and_reap(&mut child).await;
            set_download_failed(&state, download_id, model_name, "download_failed");
            return;
        }
        saw_any_json = true;

        match val.get("type").and_then(serde_json::Value::as_str) {
            Some("progress") => {
                if let (Some(done), Some(total)) = (
                    val.get("total_done").and_then(serde_json::Value::as_u64),
                    val.get("total_bytes").and_then(serde_json::Value::as_u64),
                ) {
                    update_download_view_if_current(
                        &state,
                        download_id,
                        ModelDownloadStatusView::Downloading {
                            model: model_name.clone(),
                            downloaded_bytes: done,
                            total_bytes: total,
                        },
                    );
                }
            }
            Some("result") if val.get("ok") == Some(&serde_json::Value::Bool(true)) => {
                let bytes = val
                    .get("total_bytes")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(fallback_total_bytes);
                final_outcome = Some(Ok(bytes));
            }
            Some("error") => {
                let code = val
                    .get("code")
                    .and_then(serde_json::Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("download_failed")
                    .to_string();
                final_outcome = Some(Err(code));
            }
            _ => {
                kill_and_reap(&mut child).await;
                set_download_failed(&state, download_id, model_name, "download_failed");
                return;
            }
        }
    }

    let exit_status = tokio::select! {
        biased;
        _ = &mut cancel_rx => {
            kill_and_reap(&mut child).await;
            finish_download_if_current(&state, download_id, ModelDownloadStatusView::Idle);
            return;
        }
        res = child.wait() => res,
    };
    let exit_code = exit_status.ok().and_then(|s| s.code());

    if exit_code == Some(2) && !saw_any_json {
        set_download_failed(&state, download_id, model_name, "silt_outdated");
        return;
    }

    match final_outcome {
        Some(Ok(total_bytes)) if exit_code == Some(0) => {
            let completed = ModelDownloadStatusView::Completed {
                model: model_name.clone(),
                total_bytes,
            };
            // Download already succeeded: publish `Completed` immediately so even if the
            // subsequent best-effort reload probe is cancelled, status remains `Completed`.
            update_download_view_if_current(&state, download_id, completed.clone());

            // Cancellably check whether the downloaded model is already active in `config.toml`
            // and trigger a best-effort daemon reload (§17.4).
            if let Some(list) = run_list_cancellable(&paths, list_timeout, &mut cancel_rx).await
                && list.config.state == "builtin"
                && list.config.active_model.as_deref() == Some(model_name.as_str())
            {
                tokio::select! {
                    biased;
                    _ = &mut cancel_rx => {}
                    () = transport.send_embedding_reload_best_effort() => {}
                }
            }

            finish_download_if_current(&state, download_id, completed);
        }
        Some(Err(code)) => {
            set_download_failed(&state, download_id, model_name, &code);
        }
        _ => {
            set_download_failed(&state, download_id, model_name, "download_failed");
        }
    }
}

/// Run `silt embedding list --json` in a way that listens to `cancel_rx` throughout stdout reading
/// and process wait, explicitly killing and reaping the child if cancelled or timed out.
async fn run_list_cancellable(
    paths: &SiltbedPaths,
    timeout: Duration,
    cancel_rx: &mut oneshot::Receiver<()>,
) -> Option<RawListResult> {
    let bin = installed_silt_binary(paths)?;
    let mut cmd = Command::new(bin);
    cmd.args(["embedding", "list", "--json"])
        .env(SILTBED_HOME_ENV, paths.root())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = cmd.spawn().ok()?;
    let started = Instant::now();

    let Some(stdout) = child.stdout.take() else {
        kill_and_reap(&mut child).await;
        return None;
    };

    let mut buf = Vec::new();
    let read_fut = async {
        let mut limited = stdout.take((MAX_SILT_STDOUT_BYTES + 1) as u64);
        limited.read_to_end(&mut buf).await
    };
    let remaining = timeout.saturating_sub(started.elapsed());
    let read_ok = tokio::select! {
        biased;
        _ = &mut *cancel_rx => {
            kill_and_reap(&mut child).await;
            return None;
        }
        res = tokio::time::timeout(remaining, read_fut) => {
            matches!(res, Ok(Ok(_))) && buf.len() <= MAX_SILT_STDOUT_BYTES
        }
    };
    if !read_ok {
        kill_and_reap(&mut child).await;
        return None;
    }

    let remaining = timeout.saturating_sub(started.elapsed());
    let status = tokio::select! {
        biased;
        _ = &mut *cancel_rx => {
            kill_and_reap(&mut child).await;
            return None;
        }
        res = tokio::time::timeout(remaining, child.wait()) => {
            if let Ok(Ok(status)) = res {
                status
            } else {
                kill_and_reap(&mut child).await;
                return None;
            }
        }
    };

    let stdout_text = String::from_utf8(buf).ok()?;
    parse_silt_json_output(&stdout_text, status.code(), false).ok()
}

fn set_download_failed(
    state: &Arc<StdMutex<DownloadState>>,
    download_id: u64,
    model: String,
    code: &str,
) {
    finish_download_if_current(
        state,
        download_id,
        ModelDownloadStatusView::Failed {
            model,
            code: code.to_string(),
            message: translate_error_code(code),
        },
    );
}

/// Read up to `max_bytes` until `\n` or EOF. Returns `Ok(None)` if line exceeds `max_bytes`.
async fn read_bounded_line<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<Option<usize>> {
    let mut read_total = 0usize;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(Some(read_total));
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if read_total + take > max_bytes {
                return Ok(None);
            }
            buf.extend_from_slice(&available[..take]);
            reader.consume(take);
            return Ok(Some(read_total + take));
        }
        let len = available.len();
        if read_total + len > max_bytes {
            return Ok(None);
        }
        buf.extend_from_slice(available);
        reader.consume(len);
        read_total += len;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn download_manager_stale_id_cannot_overwrite_newer_download_state() {
        let mgr = DownloadManager::new();
        let (cancel_tx, _cancel_rx) = oneshot::channel();
        let (_done_tx, done_rx) = watch::channel(false);
        let task = tokio::spawn(std::future::pending::<()>());
        {
            let mut guard = mgr.state.lock().unwrap();
            guard.next_id = 2;
            guard.view = ModelDownloadStatusView::Downloading {
                model: "m2".into(),
                downloaded_bytes: 50,
                total_bytes: 100,
            };
            guard.active = Some(ActiveDownload {
                id: 2,
                cancel_tx: Some(cancel_tx),
                done_rx,
                task,
            });
        }

        // Stale ID 1 attempts every state mutation -> none may touch ID 2.
        update_download_view_if_current(&mgr.state, 1, ModelDownloadStatusView::Idle);
        finish_download_if_current(&mgr.state, 1, ModelDownloadStatusView::Idle);
        set_download_failed(&mgr.state, 1, "m1".into(), "download_failed");

        assert_eq!(
            mgr.status(),
            ModelDownloadStatusView::Downloading {
                model: "m2".into(),
                downloaded_bytes: 50,
                total_bytes: 100,
            }
        );
        assert!(mgr.is_active());

        // Matching ID 2 finishes cleanly.
        finish_download_if_current(
            &mgr.state,
            2,
            ModelDownloadStatusView::Completed {
                model: "m2".into(),
                total_bytes: 100,
            },
        );
        assert_eq!(
            mgr.status(),
            ModelDownloadStatusView::Completed {
                model: "m2".into(),
                total_bytes: 100,
            }
        );
        assert!(!mgr.is_active());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_with_timeout_aborts_stuck_task_and_kills_child() {
        let mgr = DownloadManager::new();
        let (cancel_tx, _cancel_rx) = oneshot::channel::<()>();
        let (_done_tx, done_rx) = watch::channel(false);

        let mut cmd = Command::new("/bin/sleep");
        cmd.arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let child = cmd.spawn().expect("spawn sleep");
        let pid = child.id().expect("child pid");

        // Task deliberately ignores cancel_rx so shutdown_with_timeout must hit its deadline
        // and abort the task, triggering `Child::drop` -> SIGKILL.
        let task = tokio::spawn(async move {
            let _held_child = child;
            std::future::pending::<()>().await;
        });
        {
            let mut guard = mgr.state.lock().unwrap();
            guard.next_id = 1;
            guard.view = ModelDownloadStatusView::Downloading {
                model: "m".into(),
                downloaded_bytes: 0,
                total_bytes: 10,
            };
            guard.active = Some(ActiveDownload {
                id: 1,
                cancel_tx: Some(cancel_tx),
                done_rx,
                task,
            });
        }

        let started = Instant::now();
        mgr.shutdown_with_timeout(Duration::from_millis(60)).await;
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "shutdown_with_timeout must bound wait even if cancel_rx is ignored"
        );
        assert!(!mgr.is_active());

        tokio::time::sleep(Duration::from_millis(50)).await;
        let still_alive = std::process::Command::new("/bin/kill")
            .args(["-0", &pid.to_string()])
            .status()
            .is_ok_and(|s| s.success());
        assert!(
            !still_alive,
            "aborted download child PID {pid} must be killed"
        );
    }
}
