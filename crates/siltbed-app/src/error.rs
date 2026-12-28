//! Serializable, content-free application errors for the desktop client (§11.3).
//!
//! Error messages and codes are fixed Chinese/ASCII strings and NEVER contain memory titles,
//! bodies, quotes, caller-supplied reasons, or raw transport/serde details.

use std::fmt;

use serde::{Deserialize, Serialize};
use siltbed_rpc::{ApiError, routes::error_codes};

/// Fixed machine-readable error classification returned to the desktop UI (§11.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum AppErrorKind {
    /// No daemon is running and `<SILTBED_HOME>/bin/silt` is not installed.
    NotInstalled,
    /// Could not establish a connection to `memoryd` (unreachable, spawn failed, sandbox blocked).
    DaemonUnavailable,
    /// Running daemon speaks a newer `rpc_version` than this client.
    ClientOutdated,
    /// Running daemon speaks an older `rpc_version` than this client (left untouched).
    DaemonOutdated,
    /// Running daemon returned 404 `not_found` for a route introduced after its build.
    RouteNotFound,
    /// `require_terminal` is enabled and the user has not completed presence verification.
    PresenceRequired,
    /// System presence verification was cancelled by the user or ended manually.
    PresenceCancelled,
    /// System presence verification is unavailable on this machine/account.
    PresenceUnavailable,
    /// Request arguments are invalid (validated locally or rejected by daemon with HTTP 400).
    InvalidRequest,
    /// Daemon returned a complete structured error response.
    DaemonError,
    /// A mutation request was sent on an established connection, but no complete readable
    /// response arrived (timeout, disconnect, malformed JSON, oversized response). Never retried.
    OutcomeUnknown,
}

/// Content-free error returned by all `siltbed-app` operations (§11.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct AppError {
    pub kind: AppErrorKind,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

impl AppError {
    pub(crate) fn new(kind: AppErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            code: None,
        }
    }

    pub(crate) fn with_code(
        kind: AppErrorKind,
        code: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            kind,
            message: message.into(),
            code: Some(code.into()),
        }
    }

    pub(crate) fn not_installed() -> Self {
        Self::new(
            AppErrorKind::NotInstalled,
            "尚未安装 silt，请先在终端运行 `silt setup` 完成安装。",
        )
    }

    pub(crate) fn daemon_unavailable() -> Self {
        Self::new(
            AppErrorKind::DaemonUnavailable,
            "无法连接到 Siltbed 守护进程，请确认服务状态后重试。",
        )
    }

    pub(crate) fn sandbox_blocked() -> Self {
        Self::with_code(
            AppErrorKind::DaemonUnavailable,
            "sandbox_blocked",
            "访问 Siltbed 本地目录或通信套接字被系统限制。",
        )
    }

    pub(crate) fn client_outdated() -> Self {
        Self::new(
            AppErrorKind::ClientOutdated,
            "当前客户端版本较旧，请更新客户端后再打开。",
        )
    }

    pub(crate) fn daemon_outdated() -> Self {
        Self::new(
            AppErrorKind::DaemonOutdated,
            "后台守护进程版本较旧，请先运行 `silt setup` 更新，再重新打开客户端。",
        )
    }

    pub(crate) fn route_not_found() -> Self {
        Self::with_code(
            AppErrorKind::RouteNotFound,
            error_codes::NOT_FOUND,
            "当前守护进程缺少该功能接口，请运行 `silt setup` 更新 `silt`。",
        )
    }

    pub(crate) fn presence_required() -> Self {
        Self::new(
            AppErrorKind::PresenceRequired,
            "已开启「读取要在终端里」保护，请先完成系统身份验证再查看内容。",
        )
    }

    pub(crate) fn presence_cancelled() -> Self {
        Self::new(
            AppErrorKind::PresenceCancelled,
            "系统身份验证已取消，未执行任何改动。",
        )
    }

    pub(crate) fn presence_unavailable() -> Self {
        Self::new(
            AppErrorKind::PresenceUnavailable,
            "当前设备或账户无法使用系统身份验证，无法执行改动。",
        )
    }

    pub(crate) fn invalid_request(message: &'static str) -> Self {
        Self::new(AppErrorKind::InvalidRequest, message)
    }

    pub(crate) fn memory_changed() -> Self {
        Self::with_code(
            AppErrorKind::DaemonError,
            error_codes::MEMORY_CHANGED,
            "这条记忆刚才在别处发生了变化，请刷新后再操作。",
        )
    }

    pub(crate) fn outcome_unknown() -> Self {
        Self::new(
            AppErrorKind::OutcomeUnknown,
            "改动请求已发出，但未收到完整回复，操作结果未知。系统不会自动重发，请刷新核对当前状态。",
        )
    }

    /// Map a read-side or pre-send `ApiError` into a content-free `AppError`.
    pub(crate) fn from_read_api_error(err: &ApiError, silt_installed: bool) -> Self {
        match err {
            ApiError::DaemonUnavailable { .. } => {
                if silt_installed {
                    Self::daemon_unavailable()
                } else {
                    Self::not_installed()
                }
            }
            ApiError::SpawnFailed { .. } => Self::daemon_unavailable(),
            ApiError::SandboxBlocked { .. } => Self::sandbox_blocked(),
            ApiError::Path(_) => Self::invalid_request("Siltbed 数据目录路径不合法或过长。"),
            ApiError::ClientOutdated { .. } => Self::client_outdated(),
            ApiError::DaemonOutdated { .. } => Self::daemon_outdated(),
            ApiError::Remote { status, code, .. } => map_remote_error(status.as_u16(), code),
            ApiError::RequestTooLarge { .. } => {
                Self::invalid_request("请求体积超出上限，未能发送。")
            }
            ApiError::Timeout { .. }
            | ApiError::Hyper(_)
            | ApiError::Http(_)
            | ApiError::Json(_)
            | ApiError::ResponseTooLarge { .. } => Self::new(
                AppErrorKind::DaemonUnavailable,
                "读取守护进程回复失败或超时，请稍后重试。",
            ),
            ApiError::UnsupportedPlatform => Self::new(
                AppErrorKind::DaemonUnavailable,
                "当前操作系统不支持本地 Unix 套接字通信。",
            ),
        }
    }

    /// Map an `ApiError` returned by an already-ready mutation RPC call.
    ///
    /// Mid-flight transport/timeout/decode failures become `OutcomeUnknown` and are never retried;
    /// failures before establishing a connection stay `DaemonUnavailable` / `NotInstalled`.
    pub(crate) fn from_mutation_api_error(err: &ApiError, silt_installed: bool) -> Self {
        match err {
            ApiError::Timeout { .. }
            | ApiError::Hyper(_)
            | ApiError::Json(_)
            | ApiError::ResponseTooLarge { .. } => Self::outcome_unknown(),
            ApiError::Remote { code, .. } if code == error_codes::HTTP_ERROR => {
                Self::outcome_unknown()
            }
            other => Self::from_read_api_error(other, silt_installed),
        }
    }
}

fn map_remote_error(status: u16, code: &str) -> AppError {
    if status == 404 && code == error_codes::NOT_FOUND {
        return AppError::route_not_found();
    }
    if status == 400
        || matches!(
            code,
            error_codes::BAD_REQUEST | error_codes::INVALID_JSON | error_codes::UNKNOWN_FIELD
        )
    {
        return AppError::with_code(
            AppErrorKind::InvalidRequest,
            code,
            "请求参数不符合守护进程要求。",
        );
    }

    let message = match code {
        error_codes::MEMORY_CHANGED => "这条记忆刚才在别处发生了变化，请刷新后再操作。",
        error_codes::INDEX_NOT_READY => "搜索索引正在准备中，请稍后重试。",
        error_codes::STORE_CORRUPT => {
            "本地记忆库检测到损坏，写入已暂停，请运行 `silt doctor` 检查。"
        }
        error_codes::SHUTTING_DOWN => "守护进程正在重启，请稍后重试。",
        error_codes::PAYLOAD_TOO_LARGE => "请求体积超出上限。",
        error_codes::FORBIDDEN_ORIGIN | error_codes::INVALID_HOST => "本地接口安全校验未通过。",
        _ => "守护进程返回错误，未能完成请求。",
    };
    AppError::with_code(AppErrorKind::DaemonError, code, message)
}

impl fmt::Display for AppError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for AppError {}
