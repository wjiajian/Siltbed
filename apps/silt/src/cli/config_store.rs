//! Shared strict `config.toml` I/O, drop-zeroing secret stdin reading, paired secret+config
//! atomic commit with rollback, JSON-line output, and daemon reload outcome types.
//!
//! Used by both `silt embedding … --json` (§17.1–§17.2) and `silt reflect … --json` (§11.1).

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use serde::Serialize;
use siltbed_api::ApiError;
use siltbed_core::paths::SiltbedPaths;
use siltbed_embed::config::ConfigError;
use siltbed_embed::secrets::{self, SecretError, SecretRollback};
use siltbed_human_api::HumanClient;

use crate::cli::embedding::format_secret_error;
use crate::setup::ledger::{LedgerError, ensure_private_dir, fsync_dir, write_sibling_temp_file};

pub(crate) const MAX_CONFIG_FILE_BYTES: u64 = 256 * 1024;
const CONFIG_FILE_MODE: u32 = 0o600;
const CONFIG_LOCK_FILE_NAME: &str = "config.lock";
pub(crate) const CONFIG_LOCK_TIMEOUT: Duration = Duration::from_secs(10);
const CONFIG_LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(20);

/// Preallocated maximum line size for `--key-stdin` (matches `siltbed-embed`'s 16 KiB file cap
/// plus trailing `\r\n`) so reading never reallocates unzeroed secret copies on the heap.
pub(crate) const MAX_SECRET_STDIN_BYTES: usize = 16 * 1024 + 2;

/// Typed failure reading or atomically replacing `<root>/config.toml`, carrying fixed codes
/// without ever leaking paths or raw OS error strings into JSON output.
#[derive(Debug, Clone)]
pub(crate) struct ConfigFileError {
    pub(crate) code: &'static str,
    pub(crate) message: String,
    pub(crate) after_replace: bool,
}

impl ConfigFileError {
    pub(crate) fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            after_replace: false,
        }
    }

    pub(crate) fn write_unconfirmed(message: impl Into<String>) -> Self {
        Self {
            code: "write_unconfirmed",
            message: message.into(),
            after_replace: true,
        }
    }
}

#[derive(Debug)]
pub(crate) enum DaemonReloadFailure {
    /// Worker did not confirm applying the reload within the daemon's wait cap (`reload_applied == false`).
    TimedOut,
    /// Probing the daemon socket path failed before any RPC was attempted (e.g. `ENOTDIR`/`EACCES`).
    SocketCheckFailed(io::ErrorKind),
    /// RPC/transport error talking to the daemon.
    Rpc(ApiError),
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

/// Drop-zeroing secret line buffer that never leaks its contents in `Debug`.
pub(crate) struct ZeroizingSecret {
    pub(crate) bytes: Vec<u8>,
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

    pub(crate) fn as_str(&self) -> Result<&str, std::str::Utf8Error> {
        std::str::from_utf8(&self.bytes)
    }

    pub(crate) fn is_empty(&self) -> bool {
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
pub(crate) fn write_json_line<W: Write, T: Serialize>(writer: &mut W, value: &T) -> io::Result<()> {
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

pub(crate) fn write_config_text_atomic_with_sync(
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

/// Path to the cross-process lock file under `<root>/config.lock` (`docs/REFLECT_PLAN.md` §11.2).
pub(crate) fn config_lock_path(paths: &SiltbedPaths) -> PathBuf {
    paths.root().join(CONFIG_LOCK_FILE_NAME)
}

/// Exclusive cross-process advisory file lock guard on `<root>/config.lock` serializing every
/// mutation to `config.toml` and `secrets/` (`docs/REFLECT_PLAN.md` §11.2).
///
/// The lock file is never deleted on drop so concurrent waiters never lock distinct inodes.
/// Process exit or crash releases the OS lock automatically.
pub(crate) struct ConfigStoreLock {
    _file: File,
}

impl ConfigStoreLock {
    /// Acquire the config/secrets lock with the default 10-second wait cap.
    pub(crate) fn acquire(paths: &SiltbedPaths) -> Result<Self, ConfigFileError> {
        Self::acquire_with_timeout(paths, CONFIG_LOCK_TIMEOUT)
    }

    /// Acquire the config/secrets lock with an explicit wait cap (injectable for tests).
    pub(crate) fn acquire_with_timeout(
        paths: &SiltbedPaths,
        timeout: Duration,
    ) -> Result<Self, ConfigFileError> {
        ensure_private_dir(paths.root()).map_err(|err| match err {
            LedgerError::UnsafePath(_, _) => ConfigFileError::new(
                "unsafe_config_path",
                "数据目录是符号链接或非常规目录，拒绝加锁。",
            ),
            other => {
                ConfigFileError::new("config_write_failed", format!("准备配置目录失败：{other}"))
            }
        })?;

        let lock_path = config_lock_path(paths);
        match fs::symlink_metadata(&lock_path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                    return Err(ConfigFileError::new(
                        "unsafe_config_path",
                        "配置锁文件是符号链接或非常规文件，拒绝加锁。",
                    ));
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(ConfigFileError::new(
                    "config_write_failed",
                    format!("检查配置锁文件失败（{}）。", err.kind()),
                ));
            }
        }

        let mut opts = OpenOptions::new();
        opts.create(true).read(true).write(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(CONFIG_FILE_MODE)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
        }

        let file = opts.open(&lock_path).map_err(|err| {
            if is_symlink_open_error(&err) {
                ConfigFileError::new(
                    "unsafe_config_path",
                    "配置锁文件是符号链接或非常规文件，拒绝加锁。",
                )
            } else {
                ConfigFileError::new(
                    "config_write_failed",
                    format!("打开配置锁文件失败（{}）。", err.kind()),
                )
            }
        })?;

        let meta = file.metadata().map_err(|err| {
            ConfigFileError::new(
                "config_write_failed",
                format!("读取配置锁文件属性失败（{}）。", err.kind()),
            )
        })?;
        if !meta.file_type().is_file() {
            return Err(ConfigFileError::new(
                "unsafe_config_path",
                "配置锁文件不是常规文件，拒绝加锁。",
            ));
        }

        let deadline = Instant::now() + timeout;
        loop {
            match file.try_lock() {
                Ok(()) => break,
                Err(fs::TryLockError::WouldBlock) => {
                    let now = Instant::now();
                    if now >= deadline {
                        return Err(ConfigFileError::new(
                            "config_busy",
                            "另一条命令正在修改配置或密钥，等待超时，本次未做任何修改；请稍后重试。",
                        ));
                    }
                    let sleep_for = (deadline - now).min(CONFIG_LOCK_RETRY_INTERVAL);
                    std::thread::sleep(sleep_for);
                }
                Err(fs::TryLockError::Error(err)) => {
                    return Err(ConfigFileError::new(
                        "config_write_failed",
                        format!("获取配置锁失败（{}）。", err.kind()),
                    ));
                }
            }
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(CONFIG_FILE_MODE))
                .map_err(|err| {
                    ConfigFileError::new(
                        "config_write_failed",
                        format!("设置配置锁权限失败（{}）。", err.kind()),
                    )
                })?;
        }

        Ok(Self { _file: file })
    }
}

#[cfg(unix)]
fn is_symlink_open_error(err: &io::Error) -> bool {
    matches!(err.raw_os_error(), Some(libc::ELOOP | libc::EMLINK))
}

#[cfg(not(unix))]
fn is_symlink_open_error(_err: &io::Error) -> bool {
    false
}

/// Read, transform, and atomically replace `<root>/config.toml`, returning the updated text.
///
/// Caller MUST hold [`ConfigStoreLock`] for the entire read-modify-write critical section.
pub(crate) fn update_config_file_typed_with_writer(
    paths: &SiltbedPaths,
    _lock: &ConfigStoreLock,
    describe_reason: impl FnOnce(&str) -> &'static str,
    edit: impl FnOnce(&str) -> Result<String, ConfigError>,
    write_config: impl FnOnce(&SiltbedPaths, &str) -> Result<(), ConfigFileError>,
) -> Result<String, ConfigFileError> {
    let existing = read_config_text_strict_typed(paths)?.unwrap_or_default();
    let updated = edit(&existing).map_err(|err| {
        ConfigFileError::new(
            err.code(),
            format!(
                "config.toml 无法解析（{}），原文件未被修改",
                describe_reason(err.code())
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

pub(crate) fn read_secret_from_reader<R: BufRead>(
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

pub(crate) fn read_secret_from_stdin() -> Result<ZeroizingSecret, (&'static str, String)> {
    let mut stdin = io::stdin().lock();
    read_secret_from_reader(&mut stdin)
}

/// Maximum attempts to allocate and exclusively create a brand-new secret filename when racing
/// with a concurrent command (`docs/REFLECT_PLAN.md` §11.2).
pub(crate) const MAX_SECRET_CREATE_RETRIES: usize = 16;

/// Write a secret file either via exclusive creation (`create_new = true`) or atomic in-place
/// replacement (`create_new = false`).
pub(crate) fn write_secret_mode(
    secrets_dir: &Path,
    name: &str,
    value: &str,
    create_new: bool,
) -> Result<(), SecretError> {
    if create_new {
        secrets::write_secret_create_new(secrets_dir, name, value)
    } else {
        secrets::write_secret(secrets_dir, name, value)
    }
}

pub(crate) enum CommitSecretError {
    /// Concurrent command claimed the target filename first (`O_CREAT | O_EXCL` failed); caller
    /// should re-read `config.toml` + `secrets/` and pick a fresh filename without deleting it.
    RetryCreateNew,
    Fatal {
        code: &'static str,
        message: String,
        after_replace: bool,
    },
}

/// Commit a validated `config_text` together with an optional secret file update, rolling back
/// the secret file on pre-replace failures and reporting `write_unconfirmed` whenever the
/// destination file was already replaced or rollback failed (§17.2, §11.1, §11.2).
///
/// Caller MUST hold [`ConfigStoreLock`] across the entire secret write, config replace, and any
/// rollback so no concurrent command can observe or replace the secret mid-commit.
#[allow(clippy::too_many_arguments)]
pub(crate) fn commit_config_with_optional_secret_hooks(
    paths: &SiltbedPaths,
    _lock: &ConfigStoreLock,
    config_text: &str,
    secret_name: Option<&str>,
    secret_create_new: bool,
    secret: Option<&ZeroizingSecret>,
    write_secret_fn: &mut impl FnMut(&Path, &str, &str, bool) -> Result<(), SecretError>,
    write_config_fn: &mut impl FnMut(&SiltbedPaths, &str) -> Result<(), ConfigFileError>,
    restore_secret_fn: &mut impl FnMut(&Path, &str, Option<SecretRollback>) -> Result<(), SecretError>,
) -> Result<(), CommitSecretError> {
    ensure_not_symlink_or_dir_typed(&paths.config_file()).map_err(|err| {
        CommitSecretError::Fatal {
            code: err.code,
            message: err.message,
            after_replace: false,
        }
    })?;

    // Step 1: write new secret before replacing config (§17.2, §11.2).
    // - When `secret_create_new == true`, never snapshot or touch any pre-existing file: use
    //   `O_CREAT | O_EXCL` (`AlreadyExists` signals a concurrent race to retry), and on rollback
    //   delete ONLY the newly created file (`prior = None`).
    // - When `secret_create_new == false` (same interface, same origin), snapshot the prior secret
    //   so any failure before `config.toml` replacement restores it verbatim.
    let mut rollback_state = None;
    if let (Some(sec_name), Some(secret_val)) = (secret_name, secret) {
        let secret_str = secret_val.as_str().map_err(|_| CommitSecretError::Fatal {
            code: "secret_invalid_content",
            message: "密钥内容不是有效的 UTF-8 文本。".to_owned(),
            after_replace: false,
        })?;
        let prior = if secret_create_new {
            None
        } else {
            secrets::snapshot_secret_for_rollback(&paths.secrets_dir(), sec_name).map_err(
                |err| CommitSecretError::Fatal {
                    code: err.code(),
                    message: format_secret_error(&err).to_owned(),
                    after_replace: false,
                },
            )?
        };
        let had_prior = prior.is_some();
        if let Err(err) = write_secret_fn(
            &paths.secrets_dir(),
            sec_name,
            secret_str,
            secret_create_new,
        ) {
            if secret_create_new && matches!(err, SecretError::AlreadyExists) {
                return Err(CommitSecretError::RetryCreateNew);
            }
            if err.is_after_replace() {
                if restore_secret_fn(&paths.secrets_dir(), sec_name, prior).is_err() {
                    return Err(CommitSecretError::Fatal {
                        code: "write_unconfirmed",
                        message: "密钥写入后同步失败且恢复原密钥失败，结果未知。".to_owned(),
                        after_replace: false,
                    });
                }
                return Err(CommitSecretError::Fatal {
                    code: "secret_io_error",
                    message: if had_prior {
                        "密钥写入后目录同步失败，但已恢复原来的密钥，配置没有改。"
                    } else {
                        "密钥写入后目录同步失败，已撤销本次密钥写入，配置没有改。"
                    }
                    .to_owned(),
                    after_replace: false,
                });
            }
            return Err(CommitSecretError::Fatal {
                code: err.code(),
                message: format_secret_error(&err).to_owned(),
                after_replace: false,
            });
        }
        rollback_state = Some((sec_name.to_owned(), prior));
    }

    // Step 2: atomically write config.toml; distinguish pre-replace vs post-replace failure (§17.2).
    if let Err(err) = write_config_fn(paths, config_text) {
        if err.after_replace {
            // `config.toml` has ALREADY been replaced on disk: keep BOTH new files paired and
            // surface `write_unconfirmed` without rolling back the matching secret.
            return Err(CommitSecretError::Fatal {
                code: "write_unconfirmed",
                message: err.message,
                after_replace: true,
            });
        }
        if let Some((sec_name, prior)) = rollback_state {
            let undone = if prior.is_some() {
                "已恢复原来的密钥"
            } else {
                "已撤销本次密钥写入"
            };
            if restore_secret_fn(&paths.secrets_dir(), &sec_name, prior).is_err() {
                return Err(CommitSecretError::Fatal {
                    code: "write_unconfirmed",
                    message: "配置文件写入失败且恢复原密钥失败，结果未知。".to_owned(),
                    after_replace: false,
                });
            }
            return Err(CommitSecretError::Fatal {
                code: err.code,
                message: format!("{}（{undone}）", err.message),
                after_replace: false,
            });
        }
        return Err(CommitSecretError::Fatal {
            code: err.code,
            message: err.message,
            after_replace: false,
        });
    }

    Ok(())
}

/// Directly probe the daemon UDS socket to verify whether the daemon is **definitely** not
/// running (§11.2).
///
/// Returns `true` ONLY when:
/// - the socket path does not exist (`NotFound`), or
/// - directly connecting to the socket fails with `NotFound` or `ConnectionRefused` (stale
///   socket file with no listener).
///
/// Any other outcome (including a successful connect, permission error, or other I/O error)
/// returns `false` so callers never mistake a running or legacy daemon for absent.
pub(crate) fn is_daemon_definitely_not_running(paths: &SiltbedPaths) -> bool {
    let sock = paths.daemon_socket();
    match fs::symlink_metadata(&sock) {
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => return true,
        Err(_) => return false,
    }
    match std::os::unix::net::UnixStream::connect(&sock) {
        Ok(_) => false,
        Err(err) => matches!(
            err.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
        ),
    }
}

/// File identity of a secret file captured via `symlink_metadata` without reading contents or
/// following symlinks (`docs/REFLECT_PLAN.md` §11.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SecretFileIdentity {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    len: u64,
    #[cfg(unix)]
    mtime: i64,
    #[cfg(unix)]
    mtime_nsec: i64,
    #[cfg(not(unix))]
    modified: std::time::SystemTime,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReplacedSecretSnapshot {
    /// Secret file did not exist when recorded (`NotFound`).
    Absent,
    /// Secret file was a regular non-symlink file with the captured identity.
    Regular(SecretFileIdentity),
    /// Secret file (or `secrets/`) was a symlink, non-regular file, or could not be inspected.
    Unidentifiable,
}

/// Snapshot of the previous secret file recorded under [`ConfigStoreLock`] BEFORE writing the
/// replacement `config.toml` (`docs/REFLECT_PLAN.md` §11.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReplacedSecretTarget {
    pub(crate) name: String,
    pub(crate) snapshot: ReplacedSecretSnapshot,
}

impl ReplacedSecretTarget {
    /// Record the identity of `name` under `secrets/` while holding [`ConfigStoreLock`].
    pub(crate) fn capture(paths: &SiltbedPaths, _lock: &ConfigStoreLock, name: String) -> Self {
        let snapshot = snapshot_secret_file_identity(&paths.secrets_dir(), &name);
        Self { name, snapshot }
    }
}

pub(crate) fn snapshot_secret_file_identity(
    secrets_dir: &Path,
    name: &str,
) -> ReplacedSecretSnapshot {
    if !secrets::validate_secret_name(name) {
        return ReplacedSecretSnapshot::Unidentifiable;
    }
    match fs::symlink_metadata(secrets_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return ReplacedSecretSnapshot::Unidentifiable;
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return ReplacedSecretSnapshot::Absent;
        }
        Err(_) => return ReplacedSecretSnapshot::Unidentifiable,
    }
    let path = secrets_dir.join(name);
    match fs::symlink_metadata(&path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return ReplacedSecretSnapshot::Unidentifiable;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                ReplacedSecretSnapshot::Regular(SecretFileIdentity {
                    dev: meta.dev(),
                    ino: meta.ino(),
                    len: meta.len(),
                    mtime: meta.mtime(),
                    mtime_nsec: meta.mtime_nsec(),
                })
            }
            #[cfg(not(unix))]
            {
                match meta.modified() {
                    Ok(modified) => ReplacedSecretSnapshot::Regular(SecretFileIdentity {
                        len: meta.len(),
                        modified,
                    }),
                    Err(_) => ReplacedSecretSnapshot::Unidentifiable,
                }
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => ReplacedSecretSnapshot::Absent,
        Err(_) => ReplacedSecretSnapshot::Unidentifiable,
    }
}

/// After committing a rotated secret + `config.toml` and attempting daemon reload, delete the
/// previous secret file ONLY when:
/// 1. The previous secret file existed as an identifiable regular file before writing `config.toml`
///    (if it was originally absent, never delete and return `old_key_retained = false`; if it was
///    unidentifiable, never delete and return `old_key_retained = true`),
/// 2. `reload_outcome` is `Reloaded` (daemon explicitly confirmed `reload_applied == true`), OR
///    `reload_outcome` is `NotRunning` AND a direct UDS probe confirms the daemon is definitely
///    not running (`NotFound` or `ConnectionRefused`),
/// 3. Re-acquiring [`ConfigStoreLock`] succeeds (if the lock cannot be acquired, retain the old
///    secret rather than racing another writer),
/// 4. Re-reading `config.toml` under the lock succeeds and confirms no `[embedding.*]` or
///    `[reflect.engines.*]` entry references `target.name` (ASCII case-insensitive),
/// 5. Re-inspecting `target.name` via `symlink_metadata` matches the recorded `(dev, ino, len,
///    mtime)` identity, and
/// 6. Removing the file succeeds.
///
/// Returns `true` (`old_key_retained`) whenever the old secret file was kept, replaced by another
/// file, or could not be safely identified/removed (§11.2).
pub(crate) fn cleanup_replaced_secret_after_reload(
    paths: &SiltbedPaths,
    replaced: Option<&ReplacedSecretTarget>,
    reload_outcome: DaemonReloadOutcome,
) -> bool {
    cleanup_replaced_secret_after_reload_with_timeout(
        paths,
        replaced,
        reload_outcome,
        CONFIG_LOCK_TIMEOUT,
    )
}

pub(crate) fn cleanup_replaced_secret_after_reload_with_timeout(
    paths: &SiltbedPaths,
    replaced: Option<&ReplacedSecretTarget>,
    reload_outcome: DaemonReloadOutcome,
    lock_timeout: Duration,
) -> bool {
    let Some(target) = replaced else {
        return false;
    };
    let expected_id = match &target.snapshot {
        ReplacedSecretSnapshot::Absent => return false,
        ReplacedSecretSnapshot::Unidentifiable => return true,
        ReplacedSecretSnapshot::Regular(id) => id,
    };
    let may_delete = match reload_outcome {
        DaemonReloadOutcome::Reloaded => true,
        DaemonReloadOutcome::NotRunning => is_daemon_definitely_not_running(paths),
        DaemonReloadOutcome::Outdated | DaemonReloadOutcome::Failed => false,
    };
    if !may_delete {
        return true;
    }
    let Ok(_lock) = ConfigStoreLock::acquire_with_timeout(paths, lock_timeout) else {
        return true;
    };
    let Ok(Some(current_text)) = read_config_text_strict_typed(paths) else {
        return true;
    };
    match siltbed_embed::config::is_secret_referenced_in_text(&current_text, &target.name) {
        Ok(false) => {}
        Ok(true) | Err(_) => return true,
    }
    match snapshot_secret_file_identity(&paths.secrets_dir(), &target.name) {
        ReplacedSecretSnapshot::Regular(ref current_id) if current_id == expected_id => {
            secrets::remove_secret(&paths.secrets_dir(), &target.name).is_err()
        }
        ReplacedSecretSnapshot::Absent => false,
        ReplacedSecretSnapshot::Regular(_) | ReplacedSecretSnapshot::Unidentifiable => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleanup_replaced_secret_retains_file_when_still_referenced_case_insensitively() {
        let tmp = tempfile::Builder::new()
            .prefix("sbclean")
            .tempdir_in("/tmp")
            .unwrap();
        let paths = SiltbedPaths::from_root(tmp.path().join("s"));
        secrets::write_secret(&paths.secrets_dir(), "old-key", "sk-keep-me").unwrap();
        let target = {
            let lock = ConfigStoreLock::acquire(&paths).unwrap();
            ReplacedSecretTarget::capture(&paths, &lock, "old-key".to_owned())
        };
        write_config_text_atomic(
            &paths,
            r#"version = 1
[embedding.other]
kind = "openai-compatible"
base_url = "https://other.example/v1"
model = "embed-v1"
dimensions = 256
min_similarity = 0.5
api_key = "file:OLD-KEY"
"#,
        )
        .unwrap();

        let retained = cleanup_replaced_secret_after_reload(
            &paths,
            Some(&target),
            DaemonReloadOutcome::Reloaded,
        );
        assert!(retained, "secret still referenced elsewhere must be kept");
        assert!(paths.secrets_dir().join("old-key").exists());

        // Once no entry references it, cleanup removes the file and reports `false`.
        write_config_text_atomic(&paths, "version = 1\n").unwrap();
        let retained_after = cleanup_replaced_secret_after_reload(
            &paths,
            Some(&target),
            DaemonReloadOutcome::Reloaded,
        );
        assert!(!retained_after);
        assert!(!paths.secrets_dir().join("old-key").exists());
    }

    #[test]
    fn is_daemon_definitely_not_running_distinguishes_absent_stale_and_listening_sockets() {
        let tmp = tempfile::Builder::new()
            .prefix("sbsock")
            .tempdir_in("/tmp")
            .unwrap();
        let paths = SiltbedPaths::from_root(tmp.path().join("s"));
        fs::create_dir_all(paths.run_dir()).unwrap();

        // 1. Missing socket -> definitely not running.
        assert!(is_daemon_definitely_not_running(&paths));

        // 2. Active listener -> NOT absent; cleanup under NotRunning must retain old secret!
        let sock = paths.daemon_socket();
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        assert!(!is_daemon_definitely_not_running(&paths));

        secrets::write_secret(&paths.secrets_dir(), "old-live", "sk-live").unwrap();
        let target = {
            let lock = ConfigStoreLock::acquire(&paths).unwrap();
            ReplacedSecretTarget::capture(&paths, &lock, "old-live".to_owned())
        };
        write_config_text_atomic(&paths, "version = 1\n").unwrap();
        assert!(
            cleanup_replaced_secret_after_reload(
                &paths,
                Some(&target),
                DaemonReloadOutcome::NotRunning,
            ),
            "must retain old secret when direct UDS probe shows a live listener"
        );
        assert!(paths.secrets_dir().join("old-live").exists());

        // 3. Stale unlistening socket (ConnectionRefused) -> definitely not running; deletes old secret.
        drop(listener);
        assert!(sock.exists());
        assert!(is_daemon_definitely_not_running(&paths));
        assert!(!cleanup_replaced_secret_after_reload(
            &paths,
            Some(&target),
            DaemonReloadOutcome::NotRunning,
        ));
        assert!(!paths.secrets_dir().join("old-live").exists());
    }

    #[test]
    fn config_store_lock_times_out_with_config_busy_rejects_symlinks_and_retains_old_key() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::Builder::new()
            .prefix("sblock")
            .tempdir_in("/tmp")
            .unwrap();
        let paths = SiltbedPaths::from_root(tmp.path().join("s"));
        let lock_path = config_lock_path(&paths);

        // 1. Acquire lock -> creates 0600 file; second waiter times out with `config_busy`.
        let holder = ConfigStoreLock::acquire_with_timeout(&paths, Duration::from_millis(100))
            .expect("initial acquire must succeed");
        let mode = fs::symlink_metadata(&lock_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);

        let busy = ConfigStoreLock::acquire_with_timeout(&paths, Duration::from_millis(60))
            .err()
            .expect("second acquire while held must time out");
        assert_eq!(busy.code, "config_busy");

        // Post-reload cleanup while lock is held must retain the old secret file.
        secrets::write_secret(&paths.secrets_dir(), "old-busy", "sk-keep").unwrap();
        let busy_target = ReplacedSecretTarget::capture(&paths, &holder, "old-busy".to_owned());
        write_config_text_atomic(&paths, "version = 1\n").unwrap();
        let retained = cleanup_replaced_secret_after_reload_with_timeout(
            &paths,
            Some(&busy_target),
            DaemonReloadOutcome::Reloaded,
            Duration::from_millis(60),
        );
        assert!(retained, "cleanup must retain old secret when lock is busy");
        assert!(paths.secrets_dir().join("old-busy").exists());

        // 2. Dropping lock keeps `config.lock` on disk and unblocks subsequent cleanup/acquire.
        drop(holder);
        assert!(
            lock_path.exists(),
            "lock file must never be deleted on drop"
        );
        let retained_after = cleanup_replaced_secret_after_reload_with_timeout(
            &paths,
            Some(&busy_target),
            DaemonReloadOutcome::Reloaded,
            Duration::from_millis(100),
        );
        assert!(!retained_after);
        assert!(!paths.secrets_dir().join("old-busy").exists());

        // 3. Symlink or directory at `config.lock` is rejected with `unsafe_config_path`.
        let sym_paths = SiltbedPaths::from_root(tmp.path().join("sym"));
        fs::create_dir_all(sym_paths.root()).unwrap();
        let outside = tmp.path().join("outside");
        fs::write(&outside, "sentinel").unwrap();
        std::os::unix::fs::symlink(&outside, config_lock_path(&sym_paths)).unwrap();
        let sym_err = ConfigStoreLock::acquire_with_timeout(&sym_paths, Duration::from_millis(50))
            .err()
            .expect("symlink lock path must be rejected");
        assert_eq!(sym_err.code, "unsafe_config_path");
        assert_eq!(fs::read_to_string(&outside).unwrap(), "sentinel");

        let dir_paths = SiltbedPaths::from_root(tmp.path().join("dirlock"));
        fs::create_dir_all(config_lock_path(&dir_paths)).unwrap();
        let dir_err = ConfigStoreLock::acquire_with_timeout(&dir_paths, Duration::from_millis(50))
            .err()
            .expect("directory lock path must be rejected");
        assert_eq!(dir_err.code, "unsafe_config_path");
    }

    #[test]
    fn review_failed_save_rollback_does_not_delete_concurrent_key_set_under_lock() {
        let tmp = tempfile::Builder::new()
            .prefix("sbre3")
            .tempdir_in("/tmp")
            .unwrap();
        let paths = SiltbedPaths::from_root(tmp.path().join("s"));
        let value = ZeroizingSecret {
            bytes: b"fixture-first".to_vec(),
        };

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let paths_bg = paths.clone();
        let bg = std::thread::spawn(move || {
            entered_rx.recv().unwrap();
            // Concurrent `embedding key set online` acquires the same `ConfigStoreLock` and
            // therefore waits until the failed save has finished rolling back `fixture-first`.
            let _lock = ConfigStoreLock::acquire_with_timeout(&paths_bg, Duration::from_secs(2))
                .expect("concurrent key set should acquire lock after rollback releases it");
            secrets::write_secret(&paths_bg.secrets_dir(), "online", "fixture-second").unwrap();
        });

        let result = {
            let lock = ConfigStoreLock::acquire_with_timeout(&paths, Duration::from_secs(2))
                .expect("first writer acquires lock");
            commit_config_with_optional_secret_hooks(
                &paths,
                &lock,
                "version = 1\n",
                Some("online"),
                true,
                Some(&value),
                &mut write_secret_mode,
                &mut |p: &SiltbedPaths, _: &str| {
                    assert_eq!(
                        secrets::read_secret(&p.secrets_dir(), "online")
                            .unwrap()
                            .as_str(),
                        "fixture-first"
                    );
                    entered_tx.send(()).unwrap();
                    // Give the concurrent thread a moment to hit `ConfigStoreLock` while we still
                    // hold it, then fail config write so our rollback deletes ONLY `fixture-first`.
                    std::thread::sleep(Duration::from_millis(60));
                    Err(ConfigFileError::new("config_write_failed", "fixture"))
                },
                &mut secrets::restore_secret_from_rollback,
            )
        };
        assert!(matches!(result, Err(CommitSecretError::Fatal { .. })));

        bg.join().unwrap();
        assert_eq!(
            secrets::read_secret(&paths.secrets_dir(), "online")
                .unwrap()
                .as_str(),
            "fixture-second",
            "failed save rollback under lock must not delete a concurrent key set"
        );
    }

    #[test]
    fn cleanup_replaced_secret_checks_file_identity_absent_replaced_and_symlink() {
        let tmp = tempfile::Builder::new()
            .prefix("sbid")
            .tempdir_in("/tmp")
            .unwrap();
        let paths = SiltbedPaths::from_root(tmp.path().join("s"));
        write_config_text_atomic(&paths, "version = 1\n").unwrap();

        // 1. Originally absent -> never delete a file created later, `old_key_retained = false`.
        let absent_target = {
            let lock = ConfigStoreLock::acquire(&paths).unwrap();
            ReplacedSecretTarget::capture(&paths, &lock, "was-absent".to_owned())
        };
        assert_eq!(absent_target.snapshot, ReplacedSecretSnapshot::Absent);
        secrets::write_secret(&paths.secrets_dir(), "was-absent", "sk-created-later").unwrap();
        assert!(!cleanup_replaced_secret_after_reload(
            &paths,
            Some(&absent_target),
            DaemonReloadOutcome::Reloaded,
        ));
        assert_eq!(
            secrets::read_secret(&paths.secrets_dir(), "was-absent")
                .unwrap()
                .as_str(),
            "sk-created-later"
        );

        // 2. Originally a symlink -> `Unidentifiable`, never delete, `old_key_retained = true`.
        let outside = tmp.path().join("outside-secret");
        fs::write(&outside, "sk-outside").unwrap();
        let sym_path = paths.secrets_dir().join("was-sym");
        std::os::unix::fs::symlink(&outside, &sym_path).unwrap();
        let sym_target = {
            let lock = ConfigStoreLock::acquire(&paths).unwrap();
            ReplacedSecretTarget::capture(&paths, &lock, "was-sym".to_owned())
        };
        assert_eq!(sym_target.snapshot, ReplacedSecretSnapshot::Unidentifiable);
        assert!(cleanup_replaced_secret_after_reload(
            &paths,
            Some(&sym_target),
            DaemonReloadOutcome::Reloaded,
        ));
        assert!(fs::symlink_metadata(&sym_path).is_ok());
        assert_eq!(fs::read_to_string(&outside).unwrap(), "sk-outside");

        // 3. Replaced with a new file (new inode / content) -> keep new file, `old_key_retained = true`.
        secrets::write_secret(&paths.secrets_dir(), "replaced", "sk-v1").unwrap();
        let rep_target = {
            let lock = ConfigStoreLock::acquire(&paths).unwrap();
            ReplacedSecretTarget::capture(&paths, &lock, "replaced".to_owned())
        };
        secrets::write_secret(&paths.secrets_dir(), "replaced", "sk-v2-new").unwrap();
        assert!(cleanup_replaced_secret_after_reload(
            &paths,
            Some(&rep_target),
            DaemonReloadOutcome::Reloaded,
        ));
        assert_eq!(
            secrets::read_secret(&paths.secrets_dir(), "replaced")
                .unwrap()
                .as_str(),
            "sk-v2-new"
        );

        // 4. Replaced with a symlink before cleanup -> keep untouched, `old_key_retained = true`.
        secrets::write_secret(&paths.secrets_dir(), "now-sym", "sk-orig").unwrap();
        let now_sym_target = {
            let lock = ConfigStoreLock::acquire(&paths).unwrap();
            ReplacedSecretTarget::capture(&paths, &lock, "now-sym".to_owned())
        };
        fs::remove_file(paths.secrets_dir().join("now-sym")).unwrap();
        std::os::unix::fs::symlink(&outside, paths.secrets_dir().join("now-sym")).unwrap();
        assert!(cleanup_replaced_secret_after_reload(
            &paths,
            Some(&now_sym_target),
            DaemonReloadOutcome::Reloaded,
        ));
        assert!(fs::symlink_metadata(paths.secrets_dir().join("now-sym")).is_ok());
        assert_eq!(fs::read_to_string(&outside).unwrap(), "sk-outside");
    }
}
