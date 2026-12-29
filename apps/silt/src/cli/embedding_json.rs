//! Shared embedding operations, structured `--json` streaming output, and `silt embedding add`
//! (`docs/PHASE_3_PLAN.md` §17.1–§17.2).
//!
//! Both human-readable CLI output and `--json` output execute through the same core routines here
//! so validation, config editing, secret rollback, and daemon reload semantics never diverge.

use std::fs;
use std::io::{self, BufRead, Write};
use std::ops::ControlFlow;
use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use serde::Serialize;
use siltbed_api::ApiError;
use siltbed_core::api::human::{EmbeddingStatus, HumanEmbeddingConsentRequest};
use siltbed_core::paths::SiltbedPaths;
use siltbed_embed::catalog::{self, BuiltinModel};
use siltbed_embed::config::{
    self, ConfigError, ConfiguredProfile, EmbeddingChoice, OpenAiCompatibleConfig,
    UpsertOpenAiCompatibleInput,
};
use siltbed_embed::files::{self, FileState, FilesError, Progress};
use siltbed_embed::secrets::{self, SecretError, SecretFileStatus};
use siltbed_human_api::HumanClient;

use crate::cli::embedding::{
    describe_config_reason, format_secret_error, format_status_summary,
    report_embedding_route_error,
};
use crate::cli::format::{human_client, is_route_not_found};
use crate::cli::terminal;
use crate::setup::ledger::{ensure_private_dir, fsync_dir, write_sibling_temp_file};

pub(crate) const MAX_CONFIG_FILE_BYTES: u64 = 256 * 1024;
const CONFIG_FILE_MODE: u32 = 0o600;
const JSON_PROGRESS_INTERVAL: Duration = Duration::from_millis(250);

/// Typed failure reading or atomically replacing `<root>/config.toml`, carrying fixed codes
/// without ever leaking paths or raw OS error strings into JSON output.
#[derive(Debug, Clone)]
pub(crate) struct ConfigFileError {
    pub(crate) code: &'static str,
    pub(crate) message: String,
    pub(crate) after_replace: bool,
}

impl ConfigFileError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            after_replace: false,
        }
    }

    fn write_unconfirmed(message: impl Into<String>) -> Self {
        Self {
            code: "write_unconfirmed",
            message: message.into(),
            after_replace: true,
        }
    }
}

/// Snapshot of `config.toml`, built-in models, remote profiles, and invalid profiles shared by
/// both `silt embedding list` and `silt embedding list --json`.
#[derive(Debug, Clone)]
pub(crate) struct ListSnapshot {
    pub(crate) config: ConfigSummaryJson,
    pub(crate) models: Vec<BuiltinModelJson>,
    pub(crate) remotes: Vec<RemoteProfileJson>,
    pub(crate) builtin_profiles: Vec<String>,
    pub(crate) invalid_profiles: Vec<InvalidProfileJson>,
    /// Preserved detailed message for human text output when `config.toml` cannot be read.
    pub(crate) unreadable_message: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ConfigSummaryJson {
    pub(crate) state: &'static str,
    pub(crate) reason: Option<&'static str>,
    pub(crate) active_profile: Option<String>,
    pub(crate) active_model: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct BuiltinModelJson {
    pub(crate) name: &'static str,
    pub(crate) dimensions: usize,
    pub(crate) total_bytes: u64,
    pub(crate) downloaded_bytes: u64,
    pub(crate) state: &'static str,
    pub(crate) in_use: bool,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct RemoteProfileJson {
    pub(crate) profile: String,
    pub(crate) base_url: String,
    pub(crate) host: String,
    pub(crate) model: String,
    pub(crate) dimensions: usize,
    pub(crate) min_similarity: f64,
    pub(crate) spec_id: String,
    pub(crate) key: &'static str,
    pub(crate) in_use: bool,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct InvalidProfileJson {
    pub(crate) name: String,
    pub(crate) reason: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DaemonReloadOutcome {
    Reloaded,
    NotRunning,
    Outdated,
    Failed,
}

impl DaemonReloadOutcome {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Reloaded => "reloaded",
            Self::NotRunning => "not_running",
            Self::Outdated => "outdated",
            Self::Failed => "failed",
        }
    }
}

pub(crate) struct DaemonReloadReport {
    pub(crate) outcome: DaemonReloadOutcome,
    pub(crate) status: Option<EmbeddingStatus>,
    pub(crate) error: Option<ApiError>,
}

/// Parameters for `silt embedding add` (§17.2).
pub(crate) struct AddRemoteArgs<'a> {
    pub(crate) name: &'a str,
    pub(crate) base_url: &'a str,
    pub(crate) model: &'a str,
    pub(crate) dimensions: i64,
    pub(crate) min_similarity: f64,
    pub(crate) key_stdin: bool,
    pub(crate) replace: bool,
    pub(crate) json: bool,
}

/// Preallocated maximum line size for `--key-stdin` (matches `siltbed-embed`'s 16 KiB file cap
/// plus trailing `\r\n`) so reading never reallocates unzeroed secret copies on the heap.
const MAX_SECRET_STDIN_BYTES: usize = 16 * 1024 + 2;

/// Drop-zeroing secret line buffer that never leaks its contents in `Debug`.
struct ZeroizingSecret {
    bytes: Vec<u8>,
}

impl ZeroizingSecret {
    fn with_capacity(capacity: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(capacity),
        }
    }

    fn strip_trailing_line_endings(&mut self) {
        while let Some(last) = self.bytes.last_mut() {
            if matches!(*last, b'\n' | b'\r') {
                #[allow(unsafe_code)]
                unsafe {
                    std::ptr::write_volatile(last, 0);
                }
                self.bytes.pop();
            } else {
                break;
            }
        }
    }

    fn as_str(&self) -> Result<&str, std::str::Utf8Error> {
        std::str::from_utf8(&self.bytes)
    }

    fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }
}

impl std::fmt::Debug for ZeroizingSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ZeroizingSecret([REDACTED])")
    }
}

impl Drop for ZeroizingSecret {
    fn drop(&mut self) {
        for byte in &mut self.bytes {
            #[allow(unsafe_code)]
            unsafe {
                std::ptr::write_volatile(byte, 0);
            }
        }
        self.bytes.clear();
    }
}

/// Write one JSON line to `writer` and flush immediately (§17.1).
fn write_json_line<W: Write, T: Serialize>(writer: &mut W, value: &T) -> io::Result<()> {
    serde_json::to_writer(&mut *writer, value).map_err(io::Error::other)?;
    writer.write_all(b"\n")?;
    writer.flush()
}

pub(crate) fn emit_json_error(code: &str) -> ExitCode {
    #[derive(Serialize)]
    struct ErrorLine<'a> {
        #[serde(rename = "type")]
        kind: &'static str,
        code: &'a str,
    }
    let mut out = io::stdout().lock();
    let _ = write_json_line(
        &mut out,
        &ErrorLine {
            kind: "error",
            code,
        },
    );
    ExitCode::FAILURE
}

/// Construct a `HumanClient` that spawns the daemon ONLY if absent and NEVER replaces a running
/// daemon (§4, §17.1).
pub(crate) fn human_client_no_replace(paths: &SiltbedPaths) -> HumanClient {
    let client = HumanClient::new(paths.clone());
    match std::env::current_exe() {
        Ok(exe) => client.with_daemon_executable_if_absent(exe),
        Err(_) => client.with_no_replace(),
    }
}

/// Read `<root>/config.toml` strictly without creating files or following symlinks.
pub(crate) fn read_config_text_strict_typed(
    paths: &SiltbedPaths,
) -> Result<Option<String>, ConfigFileError> {
    let path = paths.config_file();
    let meta = match fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(ConfigFileError::new(
                "config_unreadable",
                format!("无法访问 config.toml（{}）", err.kind()),
            ));
        }
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(ConfigFileError::new(
            "unsafe_config_path",
            "config.toml 必须是常规文件，不能是符号链接或目录",
        ));
    }
    if meta.len() > MAX_CONFIG_FILE_BYTES {
        return Err(ConfigFileError::new(
            "config_too_large",
            "config.toml 超过大小上限",
        ));
    }
    let bytes = fs::read(&path).map_err(|err| {
        ConfigFileError::new(
            "config_unreadable",
            format!("读取 config.toml 失败（{}）", err.kind()),
        )
    })?;
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| ConfigFileError::new("invalid_utf8", "config.toml 不是有效的 UTF-8 文本"))
}

/// Atomically write `content` to `<root>/config.toml` with mode `0600` and symlink protection.
pub(crate) fn write_config_text_atomic(
    paths: &SiltbedPaths,
    content: &str,
) -> Result<(), ConfigFileError> {
    write_config_text_atomic_with_sync(paths, content, |dir| {
        fsync_dir(dir).map_err(|err| err.to_string())
    })
}

fn write_config_text_atomic_with_sync(
    paths: &SiltbedPaths,
    content: &str,
    sync_dir: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<(), ConfigFileError> {
    ensure_private_dir(paths.root()).map_err(|err| {
        ConfigFileError::new("config_write_failed", format!("准备配置目录失败：{err}"))
    })?;

    let cfg_path = paths.config_file();
    ensure_not_symlink_or_dir_typed(&cfg_path)?;

    let tmp_path = write_sibling_temp_file(paths.root(), content.as_bytes(), CONFIG_FILE_MODE)
        .map_err(|err| {
            ConfigFileError::new(
                "config_write_failed",
                format!("写入临时配置文件失败：{err}"),
            )
        })?;

    if let Err(err) = ensure_not_symlink_or_dir_typed(&cfg_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp_path, &cfg_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(ConfigFileError::new(
            "config_write_failed",
            format!("替换 config.toml 失败（{}）", err.kind()),
        ));
    }

    // `config.toml` has ALREADY been replaced on disk; a subsequent directory sync failure
    // must be surfaced as `write_unconfirmed` (§17.1, §17.2).
    sync_dir(paths.root()).map_err(|err| {
        ConfigFileError::write_unconfirmed(format!("替换 config.toml 后同步配置目录失败：{err}"))
    })?;
    Ok(())
}

/// Read, transform, and atomically replace `<root>/config.toml`, returning the updated text.
fn update_config_file_typed_with_writer(
    paths: &SiltbedPaths,
    edit: impl FnOnce(&str) -> Result<String, ConfigError>,
    write_config: impl FnOnce(&SiltbedPaths, &str) -> Result<(), ConfigFileError>,
) -> Result<String, ConfigFileError> {
    let existing = read_config_text_strict_typed(paths)?.unwrap_or_default();
    let updated = edit(&existing).map_err(|err| {
        ConfigFileError::new(
            err.code(),
            format!(
                "config.toml 无法解析（{}），原文件未被修改",
                describe_config_reason(err.code())
            ),
        )
    })?;
    write_config(paths, &updated)?;
    Ok(updated)
}

pub(crate) fn ensure_not_symlink_or_dir_typed(path: &Path) -> Result<(), ConfigFileError> {
    match fs::symlink_metadata(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(ConfigFileError::new(
            "config_unreadable",
            format!("检查 config.toml 失败（{}）", err.kind()),
        )),
        Ok(meta) if meta.file_type().is_symlink() || !meta.file_type().is_file() => {
            Err(ConfigFileError::new(
                "unsafe_config_path",
                "config.toml 是符号链接或非常规文件，拒绝覆盖",
            ))
        }
        Ok(_) => Ok(()),
    }
}

pub(crate) fn build_remote_profile_json(
    paths: &SiltbedPaths,
    cfg: &OpenAiCompatibleConfig,
    in_use: bool,
) -> RemoteProfileJson {
    let key = match cfg.api_key_name.as_deref() {
        None => "none",
        Some(secret_name) => {
            match secrets::inspect_secret_status(&paths.secrets_dir(), secret_name) {
                SecretFileStatus::Ready => "ready",
                SecretFileStatus::Missing => "missing",
                SecretFileStatus::Unsafe => "unsafe",
            }
        }
    };
    RemoteProfileJson {
        profile: cfg.profile_name.clone(),
        base_url: cfg.base_url.clone(),
        host: cfg.host.clone(),
        model: cfg.model.clone(),
        dimensions: cfg.dimensions,
        min_similarity: cfg.min_similarity,
        spec_id: cfg.spec().id(),
        key,
        in_use,
    }
}

/// Collect the complete `list` snapshot shared by text and `--json` output (§17.1).
#[allow(clippy::too_many_lines)]
pub(crate) fn collect_list_snapshot(paths: &SiltbedPaths) -> ListSnapshot {
    let raw_text = read_config_text_strict_typed(paths);
    let mut unreadable_message = None;

    let (config_summary, active_builtin_model, active_remote_profile) = match &raw_text {
        Ok(None) => (
            ConfigSummaryJson {
                state: "absent",
                reason: None,
                active_profile: None,
                active_model: None,
            },
            None,
            None,
        ),
        Ok(Some(text)) => {
            let active_profile = config::active_profile_name(text);
            match config::parse(text) {
                EmbeddingChoice::Off => (
                    ConfigSummaryJson {
                        state: "off",
                        reason: None,
                        active_profile: None,
                        active_model: None,
                    },
                    None,
                    None,
                ),
                EmbeddingChoice::Builtin(m) => (
                    ConfigSummaryJson {
                        state: "builtin",
                        reason: None,
                        active_profile,
                        active_model: Some(m.name.to_owned()),
                    },
                    Some(m.name),
                    None,
                ),
                EmbeddingChoice::OpenAiCompatible(cfg) => {
                    let pname = cfg.profile_name.clone();
                    (
                        ConfigSummaryJson {
                            state: "remote",
                            reason: None,
                            active_profile: Some(pname.clone()),
                            active_model: Some(cfg.model),
                        },
                        None,
                        Some(pname),
                    )
                }
                EmbeddingChoice::Invalid { reason } => (
                    ConfigSummaryJson {
                        state: "invalid",
                        reason: Some(reason),
                        active_profile,
                        active_model: None,
                    },
                    None,
                    None,
                ),
            }
        }
        Err(err) => {
            unreadable_message = Some(err.message.clone());
            (
                ConfigSummaryJson {
                    state: "unreadable",
                    reason: Some(err.code),
                    active_profile: None,
                    active_model: None,
                },
                None,
                None,
            )
        }
    };

    let models_dir = paths.models_dir();
    let models = catalog::all()
        .iter()
        .map(|model| {
            let state = match files::state(&models_dir, model) {
                FileState::Missing => "missing",
                FileState::Incomplete => "incomplete",
                FileState::Ready => "ready",
            };
            BuiltinModelJson {
                name: model.name,
                dimensions: model.dimensions,
                total_bytes: model.total_bytes(),
                downloaded_bytes: files::downloaded_bytes(&models_dir, model),
                state,
                in_use: active_builtin_model == Some(model.name),
            }
        })
        .collect();

    let mut remotes = Vec::new();
    let mut builtin_profiles = Vec::new();
    let mut invalid_profiles = Vec::new();
    if let Ok(Some(ref text)) = raw_text
        && let Ok(profiles) = config::list_profiles(text)
    {
        for profile in profiles {
            match profile {
                ConfiguredProfile::Builtin { name, .. } => {
                    builtin_profiles.push(name);
                }
                ConfiguredProfile::OpenAiCompatible(cfg) => {
                    let in_use =
                        active_remote_profile.as_deref() == Some(cfg.profile_name.as_str());
                    remotes.push(build_remote_profile_json(paths, &cfg, in_use));
                }
                ConfiguredProfile::Invalid { name, reason } => {
                    invalid_profiles.push(InvalidProfileJson { name, reason });
                }
            }
        }
    }

    ListSnapshot {
        config: config_summary,
        models,
        remotes,
        builtin_profiles,
        invalid_profiles,
        unreadable_message,
    }
}

pub(crate) fn run_list_json(paths: &SiltbedPaths) -> ExitCode {
    #[derive(Serialize)]
    struct ListResultLine<'a> {
        #[serde(rename = "type")]
        kind: &'static str,
        ok: bool,
        config: &'a ConfigSummaryJson,
        models: &'a [BuiltinModelJson],
        remotes: &'a [RemoteProfileJson],
        builtin_profiles: &'a [String],
        invalid_profiles: &'a [InvalidProfileJson],
    }

    let snapshot = collect_list_snapshot(paths);
    let mut out = io::stdout().lock();
    if write_json_line(
        &mut out,
        &ListResultLine {
            kind: "result",
            ok: true,
            config: &snapshot.config,
            models: &snapshot.models,
            remotes: &snapshot.remotes,
            builtin_profiles: &snapshot.builtin_profiles,
            invalid_profiles: &snapshot.invalid_profiles,
        },
    )
    .is_err()
    {
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

/// JSON line progress throttler for `silt embedding download --json` (§17.1).
pub(crate) struct JsonDownloadReporter<W: Write> {
    writer: W,
    last_emit: Option<Instant>,
    last_total_done: Option<u64>,
    broken: bool,
}

impl<W: Write> JsonDownloadReporter<W> {
    pub(crate) fn new(writer: W) -> Self {
        Self {
            writer,
            last_emit: None,
            last_total_done: None,
            broken: false,
        }
    }

    pub(crate) fn emit_initial(&mut self, total_done: u64, total_bytes: u64) -> ControlFlow<()> {
        self.emit_progress(total_done, total_bytes, Instant::now())
    }

    pub(crate) fn on_progress(&mut self, p: Progress) -> ControlFlow<()> {
        let now = Instant::now();
        let interval_elapsed = self
            .last_emit
            .is_none_or(|prev| now.duration_since(prev) >= JSON_PROGRESS_INTERVAL);
        let reached_total =
            p.total_done >= p.total_bytes && self.last_total_done != Some(p.total_done);
        if !interval_elapsed && !reached_total {
            return ControlFlow::Continue(());
        }
        self.emit_progress(p.total_done, p.total_bytes, now)
    }

    fn emit_progress(
        &mut self,
        total_done: u64,
        total_bytes: u64,
        now: Instant,
    ) -> ControlFlow<()> {
        #[derive(Serialize)]
        struct ProgressLine {
            #[serde(rename = "type")]
            kind: &'static str,
            total_done: u64,
            total_bytes: u64,
        }
        if write_json_line(
            &mut self.writer,
            &ProgressLine {
                kind: "progress",
                total_done,
                total_bytes,
            },
        )
        .is_err()
        {
            self.broken = true;
            return ControlFlow::Break(());
        }
        self.last_emit = Some(now);
        self.last_total_done = Some(total_done);
        ControlFlow::Continue(())
    }

    #[cfg(test)]
    pub(crate) fn is_broken(&self) -> bool {
        self.broken
    }

    pub(crate) fn finish_result(
        &mut self,
        model: &BuiltinModel,
        res: Result<(), FilesError>,
    ) -> ExitCode {
        if self.broken {
            return ExitCode::FAILURE;
        }
        match res {
            Ok(()) => {
                #[derive(Serialize)]
                struct DownloadOk<'a> {
                    #[serde(rename = "type")]
                    kind: &'static str,
                    ok: bool,
                    model: &'a str,
                    total_bytes: u64,
                }
                if write_json_line(
                    &mut self.writer,
                    &DownloadOk {
                        kind: "result",
                        ok: true,
                        model: model.name,
                        total_bytes: model.total_bytes(),
                    },
                )
                .is_err()
                {
                    return ExitCode::FAILURE;
                }
                ExitCode::SUCCESS
            }
            Err(err) => {
                #[derive(Serialize)]
                struct ErrorLine<'a> {
                    #[serde(rename = "type")]
                    kind: &'static str,
                    code: &'a str,
                }
                let _ = write_json_line(
                    &mut self.writer,
                    &ErrorLine {
                        kind: "error",
                        code: err.code(),
                    },
                );
                ExitCode::FAILURE
            }
        }
    }
}

pub(crate) fn run_download_json(
    paths: &SiltbedPaths,
    model_name: &str,
    from: Option<&Path>,
) -> ExitCode {
    let Some(model) = catalog::find(model_name) else {
        return emit_json_error("unknown_model");
    };

    let models_dir = paths.models_dir();
    let initial_done = files::downloaded_bytes(&models_dir, model);
    let mut reporter = JsonDownloadReporter::new(io::stdout());
    if reporter
        .emit_initial(initial_done, model.total_bytes())
        .is_break()
    {
        return ExitCode::FAILURE;
    }

    let res = if let Some(dir) = from {
        files::import_cancellable(&models_dir, model, dir, &mut |p| reporter.on_progress(p))
    } else {
        files::download_cancellable(&models_dir, model, &mut |p| reporter.on_progress(p))
    };

    reporter.finish_result(model, res)
}

/// Notify a running daemon to reload embedding config without ever spawning or replacing it (§4, §17.1).
pub(crate) async fn reload_running_daemon(paths: &SiltbedPaths, json: bool) -> DaemonReloadReport {
    if !paths.daemon_socket().exists() {
        return DaemonReloadReport {
            outcome: DaemonReloadOutcome::NotRunning,
            status: None,
            error: None,
        };
    }

    // In `--json` mode, use `with_no_replace()` so an older-protocol daemon surfaces distinctly
    // as `outdated` without replacing it (§4, §17.1). In non-`--json` mode, preserve baseline
    // 78b8cb2 behavior (`HumanClient::new`, which never spawns and reports `NotRunning`).
    let client = if json {
        HumanClient::new(paths.clone()).with_no_replace()
    } else {
        HumanClient::new(paths.clone())
    };
    match client.embedding_reload().await {
        Ok(status) => DaemonReloadReport {
            outcome: DaemonReloadOutcome::Reloaded,
            status: Some(status),
            error: None,
        },
        Err(ApiError::DaemonUnavailable { .. }) => DaemonReloadReport {
            outcome: DaemonReloadOutcome::NotRunning,
            status: None,
            error: None,
        },
        Err(err @ ApiError::DaemonOutdated { .. }) => DaemonReloadReport {
            outcome: DaemonReloadOutcome::Outdated,
            status: None,
            error: Some(err),
        },
        Err(err) if is_route_not_found(&err) => DaemonReloadReport {
            outcome: DaemonReloadOutcome::Outdated,
            status: None,
            error: Some(err),
        },
        Err(err) => DaemonReloadReport {
            outcome: DaemonReloadOutcome::Failed,
            status: None,
            error: Some(err),
        },
    }
}

pub(crate) fn print_reload_report_text(report: &DaemonReloadReport) {
    match report.outcome {
        DaemonReloadOutcome::Reloaded => {
            if let Some(ref status) = report.status {
                terminal::println(&format!(
                    "已通知运行中的守护进程重新加载：{}",
                    format_status_summary(status)
                ));
            }
        }
        DaemonReloadOutcome::NotRunning => {
            terminal::println("守护进程当前未运行，配置将在下次启动守护进程时生效。");
        }
        DaemonReloadOutcome::Outdated => {
            terminal::eprintln(
                "提示：配置已保存，但运行中的旧版 memoryd 不支持向量重新加载接口；请运行 `silt stop` 重启守护进程或通过 `silt setup` 更新后生效。",
            );
        }
        DaemonReloadOutcome::Failed => {
            if let Some(ref err) = report.error {
                terminal::eprintln(&format!(
                    "提示：配置已保存，但通知守护进程重新加载失败（{err}）；配置将在重启守护进程后生效。"
                ));
            }
        }
    }
}

enum UseTarget {
    Builtin {
        model: &'static BuiltinModel,
        explicit_profile: Option<String>,
    },
    Remote(OpenAiCompatibleConfig),
}

enum UseError {
    Code { code: &'static str, message: String },
    Api(ApiError),
}

impl UseError {
    fn code(&self) -> &'static str {
        match self {
            Self::Code { code, .. } => code,
            Self::Api(err) => api_error_code(err),
        }
    }
}

fn api_error_code(err: &ApiError) -> &'static str {
    if is_route_not_found(err) {
        return "daemon_outdated";
    }
    match err {
        ApiError::DaemonOutdated { .. } => "daemon_outdated",
        ApiError::ClientOutdated { .. } => "client_outdated",
        ApiError::DaemonUnavailable { .. } | ApiError::SpawnFailed { .. } => "daemon_unavailable",
        ApiError::SandboxBlocked { .. } => "sandbox_blocked",
        _ => "daemon_error",
    }
}

fn resolve_use_target(paths: &SiltbedPaths, target_name: &str) -> Result<UseTarget, UseError> {
    if let Some(model) = catalog::find(target_name) {
        return Ok(UseTarget::Builtin {
            model,
            explicit_profile: None,
        });
    }

    let text = read_config_text_strict_typed(paths)
        .map_err(|err| UseError::Code {
            code: err.code,
            message: err.message,
        })?
        .ok_or_else(|| UseError::Code {
            code: "missing_embedding_profile",
            message: format!("未找到内置模型或配置 `{target_name}`（config.toml 不存在）"),
        })?;
    let parsed = config::parse_profile(&text, target_name).map_err(|err| UseError::Code {
        code: err.code(),
        message: format!(
            "无法解析 config.toml（{}）",
            describe_config_reason(err.code())
        ),
    })?;
    match parsed {
        Some(ConfiguredProfile::Builtin { name, model }) => Ok(UseTarget::Builtin {
            model,
            explicit_profile: Some(name),
        }),
        Some(ConfiguredProfile::OpenAiCompatible(cfg)) => Ok(UseTarget::Remote(cfg)),
        Some(ConfiguredProfile::Invalid { reason, .. }) => Err(UseError::Code {
            code: reason,
            message: format!(
                "配置 `{target_name}` 无效（{}），配置未修改。",
                describe_config_reason(reason)
            ),
        }),
        None => Err(UseError::Code {
            code: "missing_embedding_profile",
            message: format!("未找到内置模型或配置 `{target_name}`"),
        }),
    }
}

struct UseSuccess {
    profile: String,
    model: String,
    remote_host: Option<String>,
    reload: DaemonReloadReport,
}

#[allow(clippy::too_many_lines)]
async fn execute_use_with_writer(
    paths: &SiltbedPaths,
    target_name: &str,
    expect_spec: Option<&str>,
    expect_consent_revision: Option<i64>,
    json: bool,
    write_config: impl FnOnce(&SiltbedPaths, &str) -> Result<(), ConfigFileError>,
) -> Result<UseSuccess, UseError> {
    let target = resolve_use_target(paths, target_name)?;

    match target {
        UseTarget::Builtin {
            model,
            explicit_profile,
        } => {
            if let Some(expected) = expect_spec
                && model.spec().id() != expected
            {
                return Err(UseError::Code {
                    code: "config_changed",
                    message: "当前模型规格已变化，配置未修改。".to_owned(),
                });
            }
            match files::state(&paths.models_dir(), model) {
                FileState::Ready => {}
                FileState::Missing => {
                    return Err(UseError::Code {
                        code: "model_missing",
                        message: format!(
                            "模型 {} 尚未下载，配置未修改。请先运行 `silt embedding download {}`。",
                            model.name, model.name
                        ),
                    });
                }
                FileState::Incomplete => {
                    return Err(UseError::Code {
                        code: "model_incomplete",
                        message: format!(
                            "模型 {} 文件不完整，配置未修改。请先运行 `silt embedding download {}` 补全文件。",
                            model.name, model.name
                        ),
                    });
                }
            }

            let updated = match explicit_profile.as_deref() {
                Some(profile) => update_config_file_typed_with_writer(
                    paths,
                    |text| {
                        // Re-verify kind and model on the final text being written (§17.1).
                        match config::parse_profile(text, profile)? {
                            Some(ConfiguredProfile::Builtin { model: latest, .. })
                                if latest.name == model.name =>
                            {
                                config::with_profile(text, profile)
                            }
                            _ => Err(ConfigError::InvalidStructure {
                                reason: "config_changed",
                            }),
                        }
                    },
                    write_config,
                ),
                None => update_config_file_typed_with_writer(
                    paths,
                    |text| config::with_builtin(text, model),
                    write_config,
                ),
            }
            .map_err(|err| UseError::Code {
                code: err.code,
                message: err.message,
            })?;

            let active_profile = config::active_profile_name(&updated)
                .or(explicit_profile)
                .unwrap_or_else(|| "local".to_owned());
            let reload = reload_running_daemon(paths, json).await;
            Ok(UseSuccess {
                profile: active_profile,
                model: model.name.to_owned(),
                remote_host: None,
                reload,
            })
        }
        UseTarget::Remote(cfg) => {
            let expected_spec_id = cfg.spec().id();
            if let Some(expected) = expect_spec
                && expected_spec_id != expected
            {
                return Err(UseError::Code {
                    code: "config_changed",
                    message: format!("配置 `{}` 的规格已变化，配置未修改。", cfg.profile_name),
                });
            }

            let client = if json {
                human_client_no_replace(paths)
            } else {
                human_client(paths)
            };
            let resp = client
                .embedding_consent(&HumanEmbeddingConsentRequest::default())
                .await
                .map_err(UseError::Api)?;

            if let Some(expected_rev) = expect_consent_revision
                && resp.revision != expected_rev
            {
                return Err(UseError::Code {
                    code: "config_changed",
                    message: format!(
                        "配置 `{}` 对应的外发同意修订号已变化，配置未修改。",
                        cfg.profile_name
                    ),
                });
            }

            let matched = resp
                .consent
                .as_ref()
                .is_some_and(|c| c.spec_id == expected_spec_id);
            if !matched {
                return Err(UseError::Code {
                    code: "consent_required",
                    message: format!(
                        "尚未同意向主机 {}（配置 `{}`，模型 {}）外发内容，配置未修改。请先运行 `silt embedding allow {}`。",
                        cfg.host, cfg.profile_name, cfg.model, cfg.profile_name
                    ),
                });
            }

            let profile_name = cfg.profile_name.clone();
            let expected_spec_for_write = expected_spec_id.clone();
            update_config_file_typed_with_writer(
                paths,
                |text| {
                    // Re-verify kind and spec_id on the exact final text being written (§17.1).
                    match config::parse_profile(text, &profile_name)? {
                        Some(ConfiguredProfile::OpenAiCompatible(latest))
                            if latest.spec().id() == expected_spec_for_write =>
                        {
                            config::with_profile(text, &profile_name)
                        }
                        _ => Err(ConfigError::InvalidStructure {
                            reason: "config_changed",
                        }),
                    }
                },
                write_config,
            )
            .map_err(|err| UseError::Code {
                code: err.code,
                message: err.message,
            })?;

            let reload = reload_running_daemon(paths, json).await;
            Ok(UseSuccess {
                profile: cfg.profile_name,
                model: cfg.model,
                remote_host: Some(cfg.host),
                reload,
            })
        }
    }
}

pub(crate) async fn run_use_cmd(
    paths: &SiltbedPaths,
    target_name: &str,
    expect_spec: Option<&str>,
    expect_consent_revision: Option<i64>,
    json: bool,
) -> ExitCode {
    match execute_use_with_writer(
        paths,
        target_name,
        expect_spec,
        expect_consent_revision,
        json,
        write_config_text_atomic,
    )
    .await
    {
        Ok(ok) => {
            if json {
                #[derive(Serialize)]
                struct UseOk<'a> {
                    #[serde(rename = "type")]
                    kind: &'static str,
                    ok: bool,
                    profile: &'a str,
                    model: &'a str,
                    daemon: &'static str,
                }
                let mut out = io::stdout().lock();
                if write_json_line(
                    &mut out,
                    &UseOk {
                        kind: "result",
                        ok: true,
                        profile: &ok.profile,
                        model: &ok.model,
                        daemon: ok.reload.outcome.as_str(),
                    },
                )
                .is_err()
                {
                    return ExitCode::FAILURE;
                }
                ExitCode::SUCCESS
            } else {
                if let Some(host) = ok.remote_host {
                    terminal::println(&format!(
                        "已将向量配置切换为 `{}`（内容会发到 {}，模型 {}）。",
                        ok.profile, host, ok.model
                    ));
                } else {
                    terminal::println(&format!("已将向量模型配置为 {}。", ok.model));
                }
                print_reload_report_text(&ok.reload);
                ExitCode::SUCCESS
            }
        }
        Err(err) => {
            if json {
                emit_json_error(err.code())
            } else {
                match err {
                    UseError::Code { message, .. } => {
                        terminal::eprintln(&format!("错误：{message}"));
                        ExitCode::FAILURE
                    }
                    UseError::Api(api_err) => report_embedding_route_error(&api_err),
                }
            }
        }
    }
}

struct OffSuccess {
    existed: bool,
    reload: DaemonReloadReport,
}

async fn execute_off_with_writer(
    paths: &SiltbedPaths,
    json: bool,
    write_config: impl FnOnce(&SiltbedPaths, &str) -> Result<(), ConfigFileError>,
) -> Result<OffSuccess, ConfigFileError> {
    let cfg_path = paths.config_file();
    let exists = match fs::symlink_metadata(&cfg_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return Err(ConfigFileError::new(
                    "unsafe_config_path",
                    "config.toml 是符号链接或非常规文件，拒绝修改以保护本机文件。",
                ));
            }
            true
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => false,
        Err(err) => {
            return Err(ConfigFileError::new(
                "config_unreadable",
                format!("无法检查 config.toml（{}）。", err.kind()),
            ));
        }
    };

    if exists
        && let Err(err) =
            update_config_file_typed_with_writer(paths, config::with_off, write_config)
    {
        // If config.toml was ALREADY replaced before directory sync failed, still notify the
        // running daemon to reload off before surfacing `write_unconfirmed` (§17.1).
        if err.after_replace {
            let _ = reload_running_daemon(paths, json).await;
        }
        return Err(err);
    }
    let reload = reload_running_daemon(paths, json).await;
    Ok(OffSuccess {
        existed: exists,
        reload,
    })
}

pub(crate) async fn run_off_cmd(paths: &SiltbedPaths, json: bool) -> ExitCode {
    match execute_off_with_writer(paths, json, write_config_text_atomic).await {
        Ok(ok) => {
            if json {
                #[derive(Serialize)]
                struct OffOk {
                    #[serde(rename = "type")]
                    kind: &'static str,
                    ok: bool,
                    daemon: &'static str,
                }
                let mut out = io::stdout().lock();
                if write_json_line(
                    &mut out,
                    &OffOk {
                        kind: "result",
                        ok: true,
                        daemon: ok.reload.outcome.as_str(),
                    },
                )
                .is_err()
                {
                    return ExitCode::FAILURE;
                }
                ExitCode::SUCCESS
            } else {
                if ok.existed {
                    terminal::println(
                        "已关闭向量补算（已算好的向量库文件仍保留，再次开启可继续使用；下次硬删除时会被清理）。",
                    );
                } else {
                    terminal::println("向量补算已处于关闭状态。");
                }
                print_reload_report_text(&ok.reload);
                ExitCode::SUCCESS
            }
        }
        Err(err) => {
            if json {
                emit_json_error(err.code)
            } else {
                terminal::eprintln(&format!("错误：{}", err.message));
                ExitCode::FAILURE
            }
        }
    }
}

fn read_secret_from_reader<R: BufRead>(
    reader: &mut R,
) -> Result<ZeroizingSecret, (&'static str, String)> {
    // Preallocate the full bounded capacity inside `ZeroizingSecret` so reading never reallocates
    // unzeroed copies on the heap and any early error wipes all read bytes on drop.
    let mut secret = ZeroizingSecret::with_capacity(MAX_SECRET_STDIN_BYTES);
    let mut read_any = false;
    loop {
        let available = reader.fill_buf().map_err(|err| {
            (
                "key_read_failed",
                format!("读取密钥输入失败（{}）。", err.kind()),
            )
        })?;
        if available.is_empty() {
            break;
        }
        read_any = true;
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if secret.bytes.len() + take > MAX_SECRET_STDIN_BYTES {
                reader.consume(take);
                return Err(("secret_too_large", "密钥长度超过上限。".to_owned()));
            }
            secret.bytes.extend_from_slice(&available[..take]);
            reader.consume(take);
            break;
        }
        let len = available.len();
        if secret.bytes.len() + len > MAX_SECRET_STDIN_BYTES {
            reader.consume(len);
            return Err(("secret_too_large", "密钥长度超过上限。".to_owned()));
        }
        secret.bytes.extend_from_slice(available);
        reader.consume(len);
    }

    secret.strip_trailing_line_endings();
    if !read_any || secret.is_empty() {
        return Err(("key_empty", "密钥不能为空。".to_owned()));
    }
    let secret_str = secret.as_str().map_err(|_| {
        (
            "secret_invalid_content",
            "密钥内容不是有效的 UTF-8 文本。".to_owned(),
        )
    })?;
    if let Err(err) = secrets::validate_secret_input(secret_str) {
        let code = if matches!(err, SecretError::InvalidContent) && secret.is_empty() {
            "key_empty"
        } else {
            err.code()
        };
        return Err((code, format_secret_error(&err).to_owned()));
    }
    Ok(secret)
}

fn read_secret_from_stdin() -> Result<ZeroizingSecret, (&'static str, String)> {
    let mut stdin = io::stdin().lock();
    read_secret_from_reader(&mut stdin)
}

fn execute_add_remote(
    paths: &SiltbedPaths,
    args: &AddRemoteArgs<'_>,
) -> Result<RemoteProfileJson, (&'static str, String)> {
    // Step 1: validate every input & read optional secret before touching disk (§17.2).
    let dimensions = usize::try_from(args.dimensions).map_err(|_| {
        (
            "invalid_dimensions",
            describe_config_reason("invalid_dimensions").to_owned(),
        )
    })?;

    let secret = if args.key_stdin {
        Some(read_secret_from_stdin()?)
    } else {
        None
    };

    execute_add_remote_with_hooks(
        paths,
        args,
        dimensions,
        secret.as_ref(),
        secrets::write_secret,
        write_config_text_atomic,
        secrets::restore_secret_from_rollback,
    )
}

fn execute_add_remote_with_hooks(
    paths: &SiltbedPaths,
    args: &AddRemoteArgs<'_>,
    dimensions: usize,
    secret: Option<&ZeroizingSecret>,
    write_secret_fn: impl FnOnce(&Path, &str, &str) -> Result<(), SecretError>,
    write_config_fn: impl FnOnce(&SiltbedPaths, &str) -> Result<(), ConfigFileError>,
    restore_secret_fn: impl FnOnce(
        &Path,
        &str,
        Option<secrets::SecretRollback>,
    ) -> Result<(), SecretError>,
) -> Result<RemoteProfileJson, (&'static str, String)> {
    let existing_text = read_config_text_strict_typed(paths)
        .map_err(|err| (err.code, err.message))?
        .unwrap_or_default();

    let upserted = config::upsert_openai_compatible(
        &existing_text,
        &UpsertOpenAiCompatibleInput {
            name: args.name,
            base_url: args.base_url,
            model: args.model,
            dimensions,
            min_similarity: args.min_similarity,
            replace: args.replace,
            set_api_key: args.key_stdin,
        },
    )
    .map_err(|err| (err.code(), describe_config_reason(err.code()).to_owned()))?;

    ensure_not_symlink_or_dir_typed(&paths.config_file()).map_err(|err| (err.code, err.message))?;

    // Step 2: snapshot prior secret (if any) and write new secret before writing config (§17.2).
    let mut rollback_state = None;
    if let (Some(secret_name), Some(secret_val)) = (upserted.secret_name.as_deref(), secret) {
        let secret_str = secret_val.as_str().map_err(|_| {
            (
                "secret_invalid_content",
                "密钥内容不是有效的 UTF-8 文本。".to_owned(),
            )
        })?;
        let prior = secrets::snapshot_secret_for_rollback(&paths.secrets_dir(), secret_name)
            .map_err(|err| (err.code(), format_secret_error(&err).to_owned()))?;
        let had_prior = prior.is_some();
        if let Err(err) = write_secret_fn(&paths.secrets_dir(), secret_name, secret_str) {
            if err.is_after_replace() {
                // Secret file WAS replaced before directory sync failed: restore prior secret so
                // secret and config stay paired; if restore also fails, report `write_unconfirmed`.
                if restore_secret_fn(&paths.secrets_dir(), secret_name, prior).is_err() {
                    return Err((
                        "write_unconfirmed",
                        "密钥写入后同步失败且恢复原密钥失败，结果未知。".to_owned(),
                    ));
                }
                return Err((
                    "secret_io_error",
                    if had_prior {
                        "密钥写入后目录同步失败，但已恢复原来的密钥，配置没有改。"
                    } else {
                        "密钥写入后目录同步失败，已撤销本次密钥写入，配置没有改。"
                    }
                    .to_owned(),
                ));
            }
            return Err((err.code(), format_secret_error(&err).to_owned()));
        }
        rollback_state = Some((secret_name.to_owned(), prior));
    }

    // Step 3: atomically write config.toml; distinguish pre-replace vs post-replace failure (§17.2).
    if let Err(err) = write_config_fn(paths, &upserted.config_text) {
        if err.after_replace {
            // `config.toml` has ALREADY been replaced on disk: keep BOTH new files paired and
            // surface `write_unconfirmed` without rolling back the matching secret.
            return Err(("write_unconfirmed", err.message));
        }
        if let Some((secret_name, prior)) = rollback_state {
            let undone = if prior.is_some() {
                "已恢复原来的密钥"
            } else {
                "已撤销本次密钥写入"
            };
            if restore_secret_fn(&paths.secrets_dir(), &secret_name, prior).is_err() {
                return Err((
                    "write_unconfirmed",
                    "配置文件写入失败且恢复原密钥失败，结果未知。".to_owned(),
                ));
            }
            return Err((err.code, format!("{}（{undone}）", err.message)));
        }
        return Err((err.code, err.message));
    }

    Ok(build_remote_profile_json(paths, &upserted.profile, false))
}

pub(crate) fn run_add_cmd(paths: &SiltbedPaths, args: &AddRemoteArgs<'_>) -> ExitCode {
    match execute_add_remote(paths, args) {
        Ok(remote) => {
            if args.json {
                #[derive(Serialize)]
                struct AddOk<'a> {
                    #[serde(rename = "type")]
                    kind: &'static str,
                    ok: bool,
                    remote: &'a RemoteProfileJson,
                }
                let mut out = io::stdout().lock();
                if write_json_line(
                    &mut out,
                    &AddOk {
                        kind: "result",
                        ok: true,
                        remote: &remote,
                    },
                )
                .is_err()
                {
                    return ExitCode::FAILURE;
                }
                ExitCode::SUCCESS
            } else {
                terminal::println(&format!(
                    "已保存配置 `{}`（主机 {}，模型 {}，{} 维；尚未启用，未联网）。",
                    remote.profile, remote.host, remote.model, remote.dimensions
                ));
                ExitCode::SUCCESS
            }
        }
        Err((code, message)) => {
            if args.json {
                emit_json_error(code)
            } else {
                terminal::eprintln(&format!("错误：{message}"));
                ExitCode::FAILURE
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::ops::ControlFlow;
    use std::thread;

    use siltbed_embed::files::Progress;

    use super::*;

    struct BrokenPipeWriter;

    impl Write for BrokenPipeWriter {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "broken pipe"))
        }

        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "broken pipe"))
        }
    }

    #[test]
    fn json_download_reporter_throttles_emits_initial_and_breaks_on_broken_pipe() {
        let model = catalog::find("multilingual-e5-small").unwrap();
        let mut buf = Vec::new();
        let mut reporter = JsonDownloadReporter::new(&mut buf);
        assert!(reporter.emit_initial(0, 1000).is_continue());
        // Immediate second update below total_bytes must be throttled (< 250ms).
        assert!(
            reporter
                .on_progress(Progress {
                    file: "config.json",
                    file_done: 100,
                    file_total: 1000,
                    total_done: 100,
                    total_bytes: 1000,
                })
                .is_continue()
        );
        // Reaching total_bytes emits final progress before verification finishes.
        assert!(
            reporter
                .on_progress(Progress {
                    file: "config.json",
                    file_done: 1000,
                    file_total: 1000,
                    total_done: 1000,
                    total_bytes: 1000,
                })
                .is_continue()
        );
        let code = reporter.finish_result(model, Ok(()));
        assert_eq!(code, ExitCode::SUCCESS);

        let text = String::from_utf8(buf).unwrap();
        let lines: Vec<serde_json::Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0]["type"], "progress");
        assert_eq!(lines[0]["total_done"], 0);
        assert_eq!(lines[1]["type"], "progress");
        assert_eq!(lines[1]["total_done"], 1000);
        assert_eq!(lines[2]["type"], "result");
        assert_eq!(lines[2]["ok"], true);
        assert_eq!(lines[2]["model"], model.name);

        // Broken pipe on initial emit breaks immediately and marks reporter broken.
        let mut broken = JsonDownloadReporter::new(BrokenPipeWriter);
        assert!(broken.emit_initial(0, 100).is_break());
        assert!(broken.is_broken());
        assert_eq!(
            broken.finish_result(model, Err(FilesError::Cancelled)),
            ExitCode::FAILURE
        );
    }

    #[test]
    fn json_download_reporter_respects_250ms_interval_and_real_pipe_close() {
        let model = catalog::find("multilingual-e5-small").unwrap();

        let mut buf = Vec::new();
        let mut reporter = JsonDownloadReporter::new(&mut buf);
        assert!(matches!(
            reporter.emit_initial(0, 100),
            ControlFlow::Continue(())
        ));
        thread::sleep(Duration::from_millis(260));
        assert!(matches!(
            reporter.on_progress(Progress {
                file: "a.bin",
                file_done: 50,
                file_total: 100,
                total_done: 50,
                total_bytes: 100,
            }),
            ControlFlow::Continue(())
        ));
        let exit = reporter.finish_result(model, Err(FilesError::Busy));
        assert_eq!(exit, ExitCode::FAILURE);

        let text = String::from_utf8(buf).unwrap();
        let lines: Vec<serde_json::Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[1]["total_done"], 50);
        assert_eq!(lines[2]["type"], "error");
        assert_eq!(lines[2]["code"], "model_busy");
    }

    #[test]
    fn add_remote_rolls_back_secret_on_config_write_failure() {
        let tmp = tempfile::Builder::new()
            .prefix("sbrb")
            .tempdir_in("/tmp")
            .unwrap();
        let paths = SiltbedPaths::from_root(tmp.path().join("s"));
        fs::create_dir_all(paths.root()).unwrap();

        let failing_writer = |_p: &SiltbedPaths, _text: &str| {
            Err(ConfigFileError::new(
                "config_write_failed",
                "injected config write failure",
            ))
        };

        // Case 1: brand-new secret is removed when config write fails.
        let new_secret =
            read_secret_from_reader(&mut io::Cursor::new(b"temp-new-secret-value\n".as_slice()))
                .unwrap();
        let args_new = AddRemoteArgs {
            name: "rb_new",
            base_url: "https://api.example.com/v1",
            model: "m1",
            dimensions: 512,
            min_similarity: 0.5,
            key_stdin: true,
            replace: false,
            json: true,
        };
        let err = execute_add_remote_with_hooks(
            &paths,
            &args_new,
            512,
            Some(&new_secret),
            secrets::write_secret,
            failing_writer,
            secrets::restore_secret_from_rollback,
        )
        .unwrap_err();
        assert_eq!(err.0, "config_write_failed");
        assert!(err.1.contains("已撤销本次密钥写入"), "got: {}", err.1);
        assert!(
            !paths.secrets_dir().join("rb_new").exists(),
            "new secret must be deleted on config write failure"
        );

        // Case 2: replacing an existing secret restores its original bytes on config write failure.
        let original_secret = "original-secret-bytes-12345";
        let args_init = AddRemoteArgs {
            name: "online",
            base_url: "https://api.example.com/v1",
            model: "m1",
            dimensions: 512,
            min_similarity: 0.5,
            key_stdin: true,
            replace: false,
            json: true,
        };
        let orig_line = format!("{original_secret}\n");
        let orig_buf = read_secret_from_reader(&mut io::Cursor::new(orig_line.as_bytes())).unwrap();
        execute_add_remote_with_hooks(
            &paths,
            &args_init,
            512,
            Some(&orig_buf),
            secrets::write_secret,
            write_config_text_atomic,
            secrets::restore_secret_from_rollback,
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(paths.secrets_dir().join("online")).unwrap(),
            original_secret
        );

        let repl_buf = read_secret_from_reader(&mut io::Cursor::new(
            b"replacement-secret-must-rollback\n".as_slice(),
        ))
        .unwrap();
        let args_repl = AddRemoteArgs {
            name: "online",
            base_url: "https://api2.example.com/v1",
            model: "m2",
            dimensions: 1024,
            min_similarity: 0.6,
            key_stdin: true,
            replace: true,
            json: true,
        };
        let err2 = execute_add_remote_with_hooks(
            &paths,
            &args_repl,
            1024,
            Some(&repl_buf),
            secrets::write_secret,
            failing_writer,
            secrets::restore_secret_from_rollback,
        )
        .unwrap_err();
        assert_eq!(err2.0, "config_write_failed");
        assert!(err2.1.contains("已恢复原来的密钥"), "got: {}", err2.1);
        assert_eq!(
            fs::read_to_string(paths.secrets_dir().join("online")).unwrap(),
            original_secret,
            "existing secret must be restored verbatim on config write failure"
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn paired_write_failure_injection_covers_all_before_after_replace_and_rollback_cases() {
        let tmp = tempfile::Builder::new()
            .prefix("sbpair")
            .tempdir_in("/tmp")
            .unwrap();
        let paths = SiltbedPaths::from_root(tmp.path().join("s"));
        fs::create_dir_all(paths.root()).unwrap();

        let original_secret = "orig-secret-v1";
        let orig_buf =
            read_secret_from_reader(&mut io::Cursor::new(b"orig-secret-v1\n".as_slice())).unwrap();
        let args_init = AddRemoteArgs {
            name: "online",
            base_url: "https://api1.example.com/v1",
            model: "m1",
            dimensions: 512,
            min_similarity: 0.5,
            key_stdin: true,
            replace: false,
            json: true,
        };
        execute_add_remote_with_hooks(
            &paths,
            &args_init,
            512,
            Some(&orig_buf),
            secrets::write_secret,
            write_config_text_atomic,
            secrets::restore_secret_from_rollback,
        )
        .unwrap();
        let cfg_v1 = fs::read_to_string(paths.config_file()).unwrap();

        let args_v2 = AddRemoteArgs {
            name: "online",
            base_url: "https://api2.example.com/v1",
            model: "m2",
            dimensions: 1024,
            min_similarity: 0.6,
            key_stdin: true,
            replace: true,
            json: true,
        };
        let new_buf =
            read_secret_from_reader(&mut io::Cursor::new(b"new-secret-v2\n".as_slice())).unwrap();

        // 0. First key for a new provider: nothing to restore, the new file is removed again.
        let args_first = AddRemoteArgs {
            name: "second",
            replace: false,
            ..args_v2
        };
        let err_first = execute_add_remote_with_hooks(
            &paths,
            &args_first,
            1024,
            Some(&new_buf),
            |dir, name, val| {
                secrets::write_secret(dir, name, val)?;
                Err(SecretError::WriteUnconfirmed {
                    source: io::Error::other("injected secret sync fail"),
                })
            },
            write_config_text_atomic,
            secrets::restore_secret_from_rollback,
        )
        .unwrap_err();
        assert_eq!(err_first.0, "secret_io_error");
        assert!(
            err_first.1.contains("已撤销本次密钥写入，配置没有改")
                && !err_first.1.contains("原来的密钥"),
            "got: {}",
            err_first.1
        );
        assert!(!paths.secrets_dir().join("second").exists());
        assert_eq!(fs::read_to_string(paths.config_file()).unwrap(), cfg_v1);

        // 1. Secret replaced, then directory sync fails -> rolls back secret, config untouched.
        let err_sec_after = execute_add_remote_with_hooks(
            &paths,
            &args_v2,
            1024,
            Some(&new_buf),
            |dir, name, val| {
                secrets::write_secret(dir, name, val)?;
                Err(SecretError::WriteUnconfirmed {
                    source: io::Error::other("injected secret sync fail"),
                })
            },
            write_config_text_atomic,
            secrets::restore_secret_from_rollback,
        )
        .unwrap_err();
        assert_eq!(err_sec_after.0, "secret_io_error");
        assert!(
            err_sec_after.1.contains("已恢复原来的密钥，配置没有改"),
            "non-JSON text must explain secret was restored and config unchanged, got: {}",
            err_sec_after.1
        );
        assert!(
            !err_sec_after.1.contains("结果未知"),
            "non-JSON text must not say outcome unknown after successful rollback, got: {}",
            err_sec_after.1
        );
        assert_eq!(
            fs::read_to_string(paths.secrets_dir().join("online")).unwrap(),
            original_secret
        );
        assert_eq!(fs::read_to_string(paths.config_file()).unwrap(), cfg_v1);

        // 2. Secret replaced + sync fails + rollback ALSO fails -> `write_unconfirmed`.
        let err_sec_rb_fail = execute_add_remote_with_hooks(
            &paths,
            &args_v2,
            1024,
            Some(&new_buf),
            |dir, name, val| {
                secrets::write_secret(dir, name, val)?;
                Err(SecretError::WriteUnconfirmed {
                    source: io::Error::other("injected secret sync fail"),
                })
            },
            write_config_text_atomic,
            |_dir, _name, _prior| {
                Err(SecretError::Io {
                    reason: "injected_restore_fail",
                    source: io::Error::other("restore fail"),
                })
            },
        )
        .unwrap_err();
        assert_eq!(err_sec_rb_fail.0, "write_unconfirmed");
        // Restore clean state for next check.
        secrets::write_secret(&paths.secrets_dir(), "online", original_secret).unwrap();

        // 3. Config fails BEFORE replace + secret rollback fails -> `write_unconfirmed` (never ignored).
        let err_cfg_rb_fail = execute_add_remote_with_hooks(
            &paths,
            &args_v2,
            1024,
            Some(&new_buf),
            secrets::write_secret,
            |_p, _c| {
                Err(ConfigFileError::new(
                    "config_write_failed",
                    "before replace",
                ))
            },
            |_dir, _name, _prior| {
                Err(SecretError::Io {
                    reason: "injected_restore_fail",
                    source: io::Error::other("restore fail"),
                })
            },
        )
        .unwrap_err();
        assert_eq!(err_cfg_rb_fail.0, "write_unconfirmed");
        secrets::write_secret(&paths.secrets_dir(), "online", original_secret).unwrap();

        // 4. Config fails AFTER replace (fsync_dir failure) -> BOTH new secret & new config stay
        //    on disk (paired!), returns `write_unconfirmed`.
        let err_cfg_after = execute_add_remote_with_hooks(
            &paths,
            &args_v2,
            1024,
            Some(&new_buf),
            secrets::write_secret,
            |p, content| {
                write_config_text_atomic_with_sync(p, content, |_| {
                    Err("injected config dir fsync failure".to_owned())
                })
            },
            secrets::restore_secret_from_rollback,
        )
        .unwrap_err();
        assert_eq!(err_cfg_after.0, "write_unconfirmed");
        assert_eq!(
            fs::read_to_string(paths.secrets_dir().join("online")).unwrap(),
            "new-secret-v2",
            "when config was already replaced, secret must stay at the new paired value"
        );
        assert!(
            fs::read_to_string(paths.config_file())
                .unwrap()
                .contains("https://api2.example.com/v1"),
            "replaced config must remain on disk"
        );
    }

    #[tokio::test]
    async fn use_and_off_post_replace_sync_failure_reports_write_unconfirmed_and_off_still_reloads()
    {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use axum::routing::{get, post};
        use axum::{Json, Router};
        use siltbed_core::api::rpc::{HelloResponse, RPC_VERSION};
        use tokio::sync::oneshot;

        let tmp = tempfile::Builder::new()
            .prefix("sbuo")
            .tempdir_in("/tmp")
            .unwrap();
        let paths = SiltbedPaths::from_root(tmp.path().join("s"));
        fs::create_dir_all(paths.run_dir()).unwrap();

        // Mock daemon counting `/v1/human/embedding_reload`.
        let sock = paths.validated_daemon_socket().unwrap();
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let reload_calls = Arc::new(AtomicUsize::new(0));
        let rc = Arc::clone(&reload_calls);
        let router = Router::new()
            .route(
                "/v1/hello",
                get(|| async {
                    Json(HelloResponse {
                        service: "siltbed-memoryd".into(),
                        version: env!("CARGO_PKG_VERSION").into(),
                        rpc_version: RPC_VERSION,
                        store_schema_version: 5,
                        sqlite_version: "3.51.3".into(),
                        pid: std::process::id(),
                    })
                }),
            )
            .route(
                "/v1/human/embedding_reload",
                post(move || {
                    rc.fetch_add(1, Ordering::SeqCst);
                    async { Json(EmbeddingStatus::off()) }
                }),
            );
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, router)
                .with_graceful_shutdown(async {
                    let _ = stop_rx.await;
                })
                .await;
        });

        // Prepare a ready placeholder built-in model so `use` can write config.
        let model = catalog::find("multilingual-e5-small").unwrap();
        let mdir = paths.models_dir().join(model.name);
        fs::create_dir_all(&mdir).unwrap();
        for f in model.files {
            let file = fs::File::create(mdir.join(f.name)).unwrap();
            file.set_len(f.size).unwrap();
        }

        // `use` fails after replacing config.toml -> `write_unconfirmed`.
        let use_err =
            execute_use_with_writer(&paths, model.name, None, None, true, |p, content| {
                write_config_text_atomic_with_sync(p, content, |_| {
                    Err("injected sync fail".to_owned())
                })
            })
            .await
            .err()
            .expect("use must return write_unconfirmed");
        assert_eq!(use_err.code(), "write_unconfirmed");

        // `off` fails after replacing config.toml -> MUST STILL notify daemon reload, then return
        // `write_unconfirmed` (§17.1)!
        let off_err = execute_off_with_writer(&paths, true, |p, content| {
            write_config_text_atomic_with_sync(p, content, |_| Err("injected sync fail".to_owned()))
        })
        .await
        .err()
        .expect("off must return write_unconfirmed");
        assert_eq!(off_err.code, "write_unconfirmed");
        assert!(off_err.after_replace);
        assert_eq!(
            reload_calls.load(Ordering::SeqCst),
            1,
            "off must still notify running daemon to reload when post-replace sync fails"
        );

        let _ = stop_tx.send(());
        let _ = srv.await;
    }

    #[test]
    fn read_secret_from_reader_preallocates_without_reallocation_and_bounds_size() {
        let mut cursor = io::Cursor::new(b"sk-test-value-123\r\nignored-second-line\n".as_slice());
        let sec = read_secret_from_reader(&mut cursor).unwrap();
        assert_eq!(sec.as_str().unwrap(), "sk-test-value-123");
        assert_eq!(
            sec.bytes.capacity(),
            MAX_SECRET_STDIN_BYTES,
            "secret buffer must stay at preallocated capacity without reallocating"
        );

        let oversized = vec![b'a'; MAX_SECRET_STDIN_BYTES + 16];
        let err = read_secret_from_reader(&mut io::Cursor::new(oversized.as_slice())).unwrap_err();
        assert_eq!(err.0, "secret_too_large");

        let empty_err =
            read_secret_from_reader(&mut io::Cursor::new(b"\r\n".as_slice())).unwrap_err();
        assert_eq!(empty_err.0, "key_empty");
    }
}
