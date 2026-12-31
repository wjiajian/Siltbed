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

    pub(crate) fn silt_outdated() -> Self {
        Self::with_code(
            AppErrorKind::RouteNotFound,
            "silt_outdated",
            "当前安装的 `silt` 版本较旧，不支持该功能，请运行 `silt setup` 更新 `silt`。",
        )
    }

    pub(crate) fn settings_changed() -> Self {
        Self::with_code(
            AppErrorKind::DaemonError,
            "settings_changed",
            "设置在别处发生了变化，请刷新后再操作。",
        )
    }

    pub(crate) fn remote_still_active() -> Self {
        Self::with_code(
            AppErrorKind::DaemonError,
            "remote_still_active",
            translate_error_code("remote_still_active"),
        )
    }

    pub(crate) fn remote_state_unknown() -> Self {
        Self::with_code(
            AppErrorKind::DaemonError,
            "remote_state_unknown",
            translate_error_code("remote_state_unknown"),
        )
    }

    pub(crate) fn purge_in_progress() -> Self {
        Self::with_code(
            AppErrorKind::DaemonError,
            "purge_in_progress",
            translate_error_code("purge_in_progress"),
        )
    }

    pub(crate) fn maintenance_busy() -> Self {
        Self::with_code(
            AppErrorKind::DaemonError,
            "maintenance_busy",
            translate_error_code("maintenance_busy"),
        )
    }

    pub(crate) fn reflect_test_busy() -> Self {
        Self::with_code(
            AppErrorKind::DaemonError,
            "reflect_test_busy",
            translate_error_code("reflect_test_busy"),
        )
    }

    pub(crate) fn reflect_test_cancelled() -> Self {
        Self::with_code(
            AppErrorKind::DaemonError,
            "reflect_test_cancelled",
            translate_error_code("reflect_test_cancelled"),
        )
    }

    pub(crate) fn invalid_request_code(code: impl Into<String>) -> Self {
        let code_str = code.into();
        let message = translate_error_code(&code_str);
        Self::with_code(AppErrorKind::InvalidRequest, code_str, message)
    }

    pub(crate) fn from_silt_code(code: &str) -> Self {
        let kind = match code {
            "write_unconfirmed" => AppErrorKind::OutcomeUnknown,
            "silt_outdated" | "daemon_outdated" => AppErrorKind::RouteNotFound,
            "client_outdated" => AppErrorKind::ClientOutdated,
            "daemon_unavailable" | "sandbox_blocked" => AppErrorKind::DaemonUnavailable,
            "invalid_arguments"
            | "invalid_profile_name"
            | "name_reserved"
            | "profile_exists"
            | "profile_in_use"
            | "profile_not_remote"
            | "key_empty"
            | "key_in_use"
            | "key_required"
            | "no_available_profile_name"
            | "invalid_base_url"
            | "insecure_base_url"
            | "missing_base_url"
            | "invalid_model"
            | "missing_model"
            | "unknown_model"
            | "invalid_dimensions"
            | "missing_dimensions"
            | "invalid_min_similarity"
            | "missing_min_similarity"
            | "invalid_max_tokens"
            | "secret_in_prefix"
            | "invalid_prefix_length"
            | "invalid_api_key"
            | "invalid_secret_name"
            | "secret_invalid_content"
            | "secret_too_large"
            | "model_missing"
            | "model_incomplete"
            | "consent_required"
            | "host_mismatch"
            | "invalid_engine_name"
            | "engine_exists"
            | "engine_not_api"
            | "no_available_engine_name"
            | "missing_reflect_engine"
            | "invalid_reflect_engine"
            | "invalid_program"
            | "missing_program"
            | "program_missing"
            | "invalid_json_schema"
            | "unknown_engine_key" => AppErrorKind::InvalidRequest,
            _ => AppErrorKind::DaemonError,
        };
        Self::with_code(kind, code, translate_error_code(code))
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

    /// Map an `ApiError` returned by `POST /v1/human/purge` (§19.2).
    ///
    /// In addition to transport/decode failures, any 5xx response from the daemon is classified
    /// as `OutcomeUnknown` because the failure may have happened after the purge committed.
    pub(crate) fn from_purge_api_error(err: &ApiError, silt_installed: bool) -> Self {
        match err {
            ApiError::Remote { status, .. } if status.is_server_error() => Self::outcome_unknown(),
            other => Self::from_mutation_api_error(other, silt_installed),
        }
    }
}

fn map_remote_error(status: u16, code: &str) -> AppError {
    if status == 404 && code == error_codes::NOT_FOUND {
        return AppError::route_not_found();
    }
    if code == error_codes::CONSENT_CHANGED {
        return AppError::settings_changed();
    }
    if status == 400
        || matches!(
            code,
            error_codes::BAD_REQUEST | error_codes::INVALID_JSON | error_codes::UNKNOWN_FIELD
        )
    {
        let message = translate_error_code_known(code).map_or_else(
            || "请求参数不符合守护进程要求。".to_string(),
            str::to_string,
        );
        return AppError::with_code(AppErrorKind::InvalidRequest, code, message);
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
        _ => {
            return AppError::with_code(
                AppErrorKind::DaemonError,
                code,
                translate_error_code_known(code).map_or_else(
                    || "守护进程返回错误，未能完成请求。".to_string(),
                    str::to_string,
                ),
            );
        }
    };
    AppError::with_code(AppErrorKind::DaemonError, code, message)
}

/// Translate any known stable error code from `silt`, `memoryd`, or `siltbed-app` into a
/// content-free Chinese explanation; unknown codes receive a generic message plus the code (§17.4).
pub fn translate_error_code(code: &str) -> String {
    match translate_error_code_known(code) {
        Some(msg) => msg.to_string(),
        None => format!("操作未能完成（错误码：{code}）。"),
    }
}

#[allow(clippy::too_many_lines)]
pub(crate) fn translate_error_code_known(code: &str) -> Option<&'static str> {
    Some(match code {
        "settings_changed" => "设置在别处发生了变化，请刷新后再操作。",
        "silt_outdated" => {
            "当前安装的 `silt` 版本较旧，不支持该功能，请运行 `silt setup` 更新 `silt`。"
        }
        "daemon_outdated" => "后台守护进程版本较旧，请先运行 `silt setup` 更新，再重新打开客户端。",
        "client_outdated" => "当前客户端版本较旧，请更新客户端后再试。",
        "daemon_unavailable" => "无法连接到 Siltbed 守护进程，请确认服务状态后重试。",
        "sandbox_blocked" => "访问 Siltbed 本地目录或通信套接字被系统限制。",
        "daemon_error" => "守护进程返回错误，未能完成请求。",
        "silt_read_failed" => "读取本地向量配置失败，请检查 `silt` 安装状态。",
        "download_failed" => "模型下载意外中断，请重试。",
        "directory_picker_unavailable" => "当前环境无法打开系统目录选择窗口。",

        // Source directory validation (§17.3)
        error_codes::SOURCE_DIR_NOT_ABSOLUTE => "目录必须是绝对路径。",
        error_codes::SOURCE_DIR_NOT_FOUND => "所选目录不存在或不是有效目录。",
        error_codes::SOURCE_DIR_UNREADABLE => "所选目录不可读，请检查目录权限。",
        error_codes::SOURCE_DIR_TOO_BROAD => {
            "不能选择根目录、用户主目录，或 Siltbed 数据目录及其上下级目录。"
        }
        error_codes::SOURCE_DIR_OVERLAP => "所选目录与其他对话来源的目录相同或互相包含。",
        error_codes::SOURCE_DIR_INVALID => "目录路径无效或包含非法字符。",

        // Embedding config & `silt embedding add` (§17.1, §17.2)
        "invalid_toml" => "config.toml 语法无效，请检查配置文件。",
        "unsupported_version" => "不支持的 config.toml 版本。",
        "invalid_retrieval_section" => "config.toml 中的 retrieval 段格式不正确。",
        "invalid_embedding_name" => "config.toml 中的 retrieval.embedding 配置值不正确。",
        "missing_embedding_profile" => "找不到指定的向量配置项。",
        "invalid_embedding_section" => "config.toml 中的 embedding 段格式不正确。",
        "invalid_embedding_profile" => "config.toml 中的向量配置项格式不正确。",
        "missing_kind" => "向量配置缺少 kind 字段。",
        "unsupported_kind" => "当前版本不支持该向量供应商类型。",
        "missing_model" => "请填写模型名称。",
        "invalid_model" => "模型名称不能为空，且不能包含控制字符。",
        "unknown_model" => "未知的内置模型名称。",
        "missing_base_url" => "请填写接口地址。",
        "invalid_base_url" => "接口地址格式无效（禁止包含账号密码、查询参数、片段或非法字符）。",
        "insecure_base_url" => "非本机回环地址必须使用 https://。",
        "missing_dimensions" => "请填写向量维度。",
        "invalid_dimensions" => "向量维度必须为 1 到 4096 之间的整数。",
        "missing_min_similarity" => "请填写相似度门槛。",
        "invalid_min_similarity" => "相似度门槛必须在 0 到 1 之间（不含端点）。",
        "invalid_max_tokens" => "max_tokens 不能小于 64。",
        "invalid_query_prefix" => "query_prefix 必须是字符串。",
        "invalid_document_prefix" => "document_prefix 必须是字符串。",
        "secret_in_prefix" => "前缀内容中检测到疑似密钥，已拒绝保存。",
        "invalid_prefix_length" => "前缀长度接近或超过 max_tokens 上限。",
        "invalid_send_dimensions" => "send_dimensions 必须是布尔值。",
        "invalid_api_key" => "api_key 只允许使用 `file:<名称>` 引用，禁止直接写入密钥。",
        "invalid_profile_name" => "配置名称只能包含字母、数字、下划线和短横线（1–64 字符）。",
        "name_reserved" => "配置名称不能与内置模型同名。",
        "profile_exists" => "已存在同名配置。",
        "profile_in_use" => "该配置正在使用中，不能直接修改，请先停用或切换后再改。",
        "profile_not_remote" => "同名配置不是在线供应商，无法修改。",
        "key_empty" => "密钥不能为空。",
        "key_in_use" => "该密钥文件同时被其他配置引用，拒绝覆盖。",
        "key_required" => "接口地址换了主机，请重新输入密钥。",
        "key_read_failed" => "读取密钥输入失败。",
        "no_available_profile_name" => "没有可用的配置名称。",
        "unsafe_config_path" => "config.toml 是符号链接或非常规文件，拒绝读取或修改。",
        "config_too_large" => "config.toml 超过大小上限。",
        "config_unreadable" => "无法读取 config.toml，请检查文件权限。",
        "config_write_failed" => "保存 config.toml 失败，请检查目录权限。",
        "config_busy" => "另一条命令正在修改配置或密钥，请稍后再试。",
        "write_unconfirmed" => {
            "配置或密钥文件已写入但未能确认落盘，结果未知。系统不会自动重发，请刷新核对当前状态。"
        }
        "invalid_arguments" => "命令参数格式无效。",
        "invalid_utf8" => "config.toml 不是有效的 UTF-8 文本。",

        // Secrets (`SecretError::code`)
        "invalid_secret_name" => "密钥名称不合法（只允许字母、数字、下划线和短横线）。",
        "secret_missing" => "密钥文件不存在。",
        "secret_symlink" => "密钥路径不能是符号链接或非常规文件。",
        "secret_unsafe_permissions" => "密钥目录或文件权限不安全（要求目录 0700、文件 0600）。",
        "secret_invalid_content" => "密钥内容无效或包含非法控制字符。",
        "secret_too_large" => "密钥文件超过大小上限。",
        "secret_io_error" => "读写密钥文件失败。",

        // Model files & download (`FilesError::code`)
        "model_missing" => "该内置模型尚未下载，请先下载后再启用。",
        "model_incomplete" => "该内置模型文件不完整，请继续下载完成后再启用。",
        "model_busy" => "另一个任务正在下载或导入该模型，请稍后再试。",
        "file_missing" => "缺少必需的模型文件。",
        "size_mismatch" => "模型文件大小与预期不符。",
        "hash_mismatch" => "模型文件 SHA-256 校验未通过。",
        "size_exceeded" => "模型文件超过预期大小。",
        "unsafe_path" => "模型目录或文件路径不安全（拒绝符号链接）。",
        "http_error" => "下载模型时网络请求失败，请检查网络后重试。",
        "insecure_redirect" => "下载被重定向到非 HTTPS 地址，已拒绝。",
        "cancelled" => "下载已取消。",
        "io_error" => "本地磁盘读写失败。",

        // Consent & switching (§17.1, §17.4)
        "config_changed" => "在线供应商配置刚才发生了变化，请刷新后再试。",
        "consent_required" => "尚未同意向该在线供应商外发内容，请先完成同意步骤。",
        "remote_still_active" => "没能先停用这个供应商，没有提交同意。请先停用后再试。",
        "remote_state_unknown" => "没能确认后台服务现在有没有在用这个在线供应商。",
        "host_mismatch" => "输入的主机名与目标主机不完全一致。",
        "project_unsorted" => "未分类项目不能用于外发。",
        "project_no_egress" => "已标记禁止外发的项目不能选择。",
        "merged_target_not_allowed" => "已并入目标项目的源项目需要连同目标项目一起放行。",
        "merged_target_unsorted" => "并入目标属于未分类项目，不能外发。",
        "merged_target_no_egress" => "并入目标已禁止外发，不能选择。",

        // Background reflection errors & pause reasons (`docs/REFLECT_PLAN.md` §10.4, §11.1–§11.5)
        "program_missing" => "找不到指定的本机程序，或文件不可执行。",
        "program_unsupported" => "这个版本的本机程序不支持所需的隔离参数，请更新后再试。",
        "not_logged_in" => "本机 Agent 尚未登录，请先在终端完成登录。",
        "rate_limited" => "触发了本机 Agent 的速率或额度限制，稍后会自动重试。",
        "timeout" => "模型调用超时。",
        "exit_failed" => "本机 Agent 程序非正常退出。",
        "bad_output" => "模型返回的内容不符合要求格式。",
        "session_left_behind" => "检测到整理过程留下了会话文件，已暂停该引擎以防循环采集。",
        "session_check_incomplete" => "没能确认有没有留下会话记录，先暂停该引擎。",
        "http_unauthorized" => "接口鉴权失败，请检查 API 密钥。",
        "http_rate_limited" => "接口触发限流，稍后会自动重试。",
        "http_rejected" => "接口拒绝了请求，请检查模型或参数配置。",
        "http_server_error" => "接口服务端报错，稍后会自动重试。",
        "http_redirect" => "接口尝试重定向，出于安全限制已拒绝。",
        "connection_failed" => "无法连接到接口主机，请检查网络或地址配置。",
        "tls_error" => "TLS 证书校验失败。",
        "bad_response" => "接口返回内容无效或超出大小上限。",
        "api_key_missing" => "找不到或无法读取 API 密钥文件。",
        "reflect_engine_mismatch" => "后台整理配置刚才发生了变化，请刷新后再确认同意。",
        "reflect_test_busy" => "已有另一项后台整理引擎测试正在运行，请等待完成或先取消。",
        "reflect_test_cancelled" => "后台整理引擎测试已取消。",
        "invalid_reflect_section" => "config.toml 中的 [reflect] 段格式不正确。",
        "invalid_reflect_engines_section" => "config.toml 中的 [reflect.engines] 段格式不正确。",
        "unknown_reflect_key" => "config.toml 中的 [reflect] 存在未知的来源键。",
        "invalid_engine_name" => "引擎名称只能包含字母、数字、下划线和短横线（1–64 字符）。",
        "missing_reflect_engine" => "找不到指定的后台整理引擎配置。",
        "invalid_reflect_engine" => "后台整理引擎配置项格式不正确。",
        "missing_program" => "本机 Agent 配置缺少 program 路径。",
        "invalid_program" => "本机 Agent 程序路径必须是合法的绝对路径。",
        "invalid_json_schema" => "json_schema 必须是布尔值。",
        "unknown_engine_key" => "后台整理引擎配置中存在未知字段。",
        "engine_exists" => "已存在同名的后台整理引擎配置。",
        "engine_not_api" => "同名引擎不是自定义接口，无法覆盖。",
        "no_available_engine_name" => "没有可用的后台整理引擎名称。",

        // D4 hard delete & maintenance (§19.1–§19.3)
        "daemon_update_required" => {
            "后台服务较旧，不能安全地删除整个项目。请先更新后台，再重新打开客户端。"
        }
        "confirm_word_mismatch" => "确认词不匹配，请输入完整的 delete 后再执行永久删除。",
        "purge_in_progress" => "正在执行永久删除，期间不能进行其他改动操作，请等待删除完成后再试。",
        "maintenance_busy" => "同类维护操作正在进行中，请稍候完成。",
        "project_already_empty" => "这个项目已经清空，没有可删除的内容。",
        "permission_denied" => "没有权限读取目标目录，请检查目录权限。",
        "source_corrupt" => "本地记忆库文件有损坏，无法创建备份，后台写入已暂停。",
        _ => return None,
    })
}

impl fmt::Display for AppError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for AppError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_busy_maps_to_known_chinese_error() {
        let err = AppError::from_silt_code("config_busy");
        assert_eq!(err.kind, AppErrorKind::DaemonError);
        assert_eq!(err.code.as_deref(), Some("config_busy"));
        assert!(err.message.contains("正在修改配置或密钥"));
    }
}
