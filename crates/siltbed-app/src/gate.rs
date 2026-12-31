//! System user-presence verification gate and unforgeable compile-time permits (§2.3, §11.3).
//!
//! Security invariants:
//! - [`MutatePermit`], [`BatchMutatePermit`], [`CriticalPermit`], [`TightenPermit`], and
//!   [`ContentReadPermit`] contain private fields and cannot be constructed outside this module
//!   or outside `siltbed-app`.
//! - No bypass flag, environment variable, Cargo feature, or public fake [`PresenceCheck`]
//!   exists in non-test builds.
//! - Prompts are always generated inside Rust from a typed [`PromptAction`], optional item count,
//!   and optional sanitized stored title (never caller-supplied prompt text, body, or reason).
//! - Standard mutations share a 5-minute wall-clock window that resets on each admitted mutation,
//!   invalidates on clock rollback or expiry (`elapsed >= 5 min`), coalesces concurrent callers
//!   onto a single verification prompt, and cancels all waiters if the prompt fails or
//!   [`PresenceGate::end_verification`] is called.
//! - Critical operations always verify freshly and neither read nor update the 5-minute window.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::error::AppError;
use crate::sanitize::{
    format_bytes_human, sanitize_prompt_inline, sanitize_prompt_middle_ellipsis,
    sanitize_prompt_title,
};

/// Idle validity window for `Mutate`-tier presence verification (5 minutes, wall clock, §2.3).
pub const PRESENCE_WINDOW_MS: i64 = 5 * 60 * 1_000;

/// Maximum items allowed in a single batch approval (§6.2, §11.3).
pub const MAX_BATCH_APPROVE_ITEMS: usize = 20;

/// Wall-clock source returning Unix milliseconds (injectable for deterministic testing).
pub trait WallClock: Send + Sync {
    fn now_ms(&self) -> i64;
}

/// Real wall-clock implementation backed by [`SystemTime`].
#[derive(Debug, Default)]
pub struct SystemWallClock;

impl WallClock for SystemWallClock {
    fn now_ms(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
    }
}

/// Outcome returned by the platform presence verifier (Touch ID / macOS login password).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresenceOutcome {
    Verified,
    Cancelled,
    Unavailable,
}

/// Boxed future returned by [`PresenceCheck::verify`].
pub type PresenceFuture<'a> = Pin<Box<dyn Future<Output = PresenceOutcome> + Send + 'a>>;

/// Asynchronous platform user-presence check implemented by the desktop shell (§11.3).
///
/// Only the shell (`apps/desktop/src-tauri`) or test code implements this trait. Production
/// `siltbed-app` deliberately provides no mock or bypass implementation.
pub trait PresenceCheck: Send + Sync {
    fn verify<'a>(&'a self, prompt: &'a str) -> PresenceFuture<'a>;
}

/// Security category of an application action (§2.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionTier {
    /// Tightening actions: no presence verification needed.
    Tighten,
    /// Standard state mutations: requires verified status (5-minute idle window).
    Mutate,
    /// High-risk actions: always verifies freshly, never reads or extends the 5-minute window.
    Critical,
}

/// Typed action kind used by Rust to synthesize the system prompt text (§2.3, §11.3, §17.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptAction {
    Approve,
    BatchApprove,
    BatchDismiss,
    EditAndApprove,
    Dismiss,
    DismissSession,
    Archive,
    DismissArchive,
    Revoke,
    Restore,
    Pin,
    Unpin,
    UnlockRead,
    EnableSource,
    SetSourceDir,
    ResetSourceDir,
    DownloadBuiltinModel,
    UseBuiltinModel,
    UndoSession,
    CreateBackup,
    AssignReflectSource,
    SetReflectAgent,
    TestReflectEngine,
    RunReflectNow,
    CriticalHardDelete,
    CriticalRelaxAccess,
    CriticalDisableRequireTerminal,
    CriticalGrantRemoteConsent,
    CriticalEnableRemoteProvider,
    CriticalSaveSecret,
    CriticalSaveReflectApi,
    CriticalGrantReflectConsent,
}

impl PromptAction {
    pub const fn tier(self) -> ActionTier {
        match self {
            Self::Approve
            | Self::BatchApprove
            | Self::BatchDismiss
            | Self::EditAndApprove
            | Self::Dismiss
            | Self::DismissSession
            | Self::Archive
            | Self::DismissArchive
            | Self::Revoke
            | Self::Restore
            | Self::Pin
            | Self::Unpin
            | Self::UnlockRead
            | Self::EnableSource
            | Self::SetSourceDir
            | Self::ResetSourceDir
            | Self::DownloadBuiltinModel
            | Self::UseBuiltinModel
            | Self::UndoSession
            | Self::CreateBackup
            | Self::AssignReflectSource
            | Self::SetReflectAgent
            | Self::TestReflectEngine
            | Self::RunReflectNow => ActionTier::Mutate,
            Self::CriticalHardDelete
            | Self::CriticalRelaxAccess
            | Self::CriticalDisableRequireTerminal
            | Self::CriticalGrantRemoteConsent
            | Self::CriticalEnableRemoteProvider
            | Self::CriticalSaveSecret
            | Self::CriticalSaveReflectApi
            | Self::CriticalGrantReflectConsent => ActionTier::Critical,
        }
    }
}

/// Entity kind included in a hard-delete presence prompt (§19.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HardDeleteTargetKind {
    Memory,
    Event,
    Session,
    Project,
}

/// One source line rendered inside a Rust-generated reflection consent dialog (§11.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReflectConsentPromptSource {
    pub(crate) source_label: &'static str,
    pub(crate) destination: String,
    pub(crate) model: String,
    pub(crate) additional_party: bool,
}

/// Structured detail carried by D3/D4/R2 prompts so Rust formats every word (§17.4, §19.3, §11.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PromptDetail {
    None,
    AccessRelax {
        target_mode_label: &'static str,
        also_disable_terminal: bool,
    },
    SourceEnable {
        source_name: String,
    },
    SourceSetDir {
        source_name: String,
        canonical_dir: String,
    },
    SourceResetDir {
        source_name: String,
    },
    BuiltinModel {
        model_name: String,
        total_bytes: u64,
    },
    RemoteProvider {
        host: String,
        model_name: String,
        is_replace: bool,
    },
    RemoteConsent {
        host: String,
        model_name: String,
        project_count: usize,
        include_events: bool,
    },
    HardDelete {
        target_kind: HardDeleteTargetKind,
        target_label: Option<String>,
        sessions: usize,
        events: usize,
        memories: usize,
    },
    UndoSession {
        provider: String,
        memories_to_change: usize,
    },
    ReflectAssign {
        source_label: &'static str,
        target_desc: Option<String>,
        additional_party: bool,
    },
    ReflectSetAgent {
        kind_label: &'static str,
        model_label: Option<String>,
    },
    ReflectSaveApi {
        host: String,
        model_name: String,
        is_replace: bool,
    },
    ReflectTest {
        is_local_agent: bool,
        target_desc: String,
    },
    ReflectConsent {
        sources: Vec<ReflectConsentPromptSource>,
        project_count: usize,
        include_backlog: bool,
    },
}

/// Structured input from which Rust renders the presence dialog prompt (§11.3, §17.4).
///
/// Callers outside `siltbed-app` cannot supply arbitrary prompt text; any `stored_title` must
/// originate from the truth store (never from caller request text, body, or reason) and is
/// stripped of invisible characters / newlines and capped at 40 characters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PromptSpec {
    action: PromptAction,
    count: Option<usize>,
    stored_title: Option<String>,
    detail: PromptDetail,
}

impl PromptSpec {
    pub(crate) fn single(action: PromptAction, stored_title: Option<String>) -> Self {
        Self {
            action,
            count: Some(1),
            stored_title,
            detail: PromptDetail::None,
        }
    }

    pub(crate) fn batch(action: PromptAction, count: usize) -> Self {
        Self {
            action,
            count: Some(count),
            stored_title: None,
            detail: PromptDetail::None,
        }
    }

    pub(crate) fn action_only(action: PromptAction) -> Self {
        Self {
            action,
            count: None,
            stored_title: None,
            detail: PromptDetail::None,
        }
    }

    pub(crate) fn relax_access(
        target_mode_label: &'static str,
        also_disable_terminal: bool,
    ) -> Self {
        Self {
            action: PromptAction::CriticalRelaxAccess,
            count: None,
            stored_title: None,
            detail: PromptDetail::AccessRelax {
                target_mode_label,
                also_disable_terminal,
            },
        }
    }

    pub(crate) fn enable_source(source_name: String) -> Self {
        Self {
            action: PromptAction::EnableSource,
            count: None,
            stored_title: None,
            detail: PromptDetail::SourceEnable { source_name },
        }
    }

    pub(crate) fn set_source_dir(source_name: String, canonical_dir: String) -> Self {
        Self {
            action: PromptAction::SetSourceDir,
            count: None,
            stored_title: None,
            detail: PromptDetail::SourceSetDir {
                source_name,
                canonical_dir,
            },
        }
    }

    pub(crate) fn reset_source_dir(source_name: String) -> Self {
        Self {
            action: PromptAction::ResetSourceDir,
            count: None,
            stored_title: None,
            detail: PromptDetail::SourceResetDir { source_name },
        }
    }

    pub(crate) fn download_builtin_model(model_name: String, total_bytes: u64) -> Self {
        Self {
            action: PromptAction::DownloadBuiltinModel,
            count: None,
            stored_title: None,
            detail: PromptDetail::BuiltinModel {
                model_name,
                total_bytes,
            },
        }
    }

    pub(crate) fn use_builtin_model(model_name: String, total_bytes: u64) -> Self {
        Self {
            action: PromptAction::UseBuiltinModel,
            count: None,
            stored_title: None,
            detail: PromptDetail::BuiltinModel {
                model_name,
                total_bytes,
            },
        }
    }

    pub(crate) fn save_remote_provider(host: String, model_name: String, is_replace: bool) -> Self {
        Self {
            action: PromptAction::CriticalSaveSecret,
            count: None,
            stored_title: None,
            detail: PromptDetail::RemoteProvider {
                host,
                model_name,
                is_replace,
            },
        }
    }

    pub(crate) fn grant_remote_consent(
        host: String,
        model_name: String,
        project_count: usize,
        include_events: bool,
    ) -> Self {
        Self {
            action: PromptAction::CriticalGrantRemoteConsent,
            count: Some(project_count),
            stored_title: None,
            detail: PromptDetail::RemoteConsent {
                host,
                model_name,
                project_count,
                include_events,
            },
        }
    }

    pub(crate) fn enable_remote_provider(host: String, model_name: String) -> Self {
        Self {
            action: PromptAction::CriticalEnableRemoteProvider,
            count: None,
            stored_title: None,
            detail: PromptDetail::RemoteProvider {
                host,
                model_name,
                is_replace: false,
            },
        }
    }

    pub(crate) fn hard_delete(
        target_kind: HardDeleteTargetKind,
        target_label: Option<String>,
        sessions: usize,
        events: usize,
        memories: usize,
    ) -> Self {
        Self {
            action: PromptAction::CriticalHardDelete,
            count: None,
            stored_title: None,
            detail: PromptDetail::HardDelete {
                target_kind,
                target_label,
                sessions,
                events,
                memories,
            },
        }
    }

    pub(crate) fn undo_session(provider: String, memories_to_change: usize) -> Self {
        Self {
            action: PromptAction::UndoSession,
            count: Some(memories_to_change),
            stored_title: None,
            detail: PromptDetail::UndoSession {
                provider,
                memories_to_change,
            },
        }
    }

    pub(crate) fn assign_reflect_source(
        source_label: &'static str,
        target_desc: Option<String>,
        additional_party: bool,
    ) -> Self {
        Self {
            action: PromptAction::AssignReflectSource,
            count: None,
            stored_title: None,
            detail: PromptDetail::ReflectAssign {
                source_label,
                target_desc,
                additional_party,
            },
        }
    }

    pub(crate) fn set_reflect_agent(kind_label: &'static str, model_label: Option<String>) -> Self {
        Self {
            action: PromptAction::SetReflectAgent,
            count: None,
            stored_title: None,
            detail: PromptDetail::ReflectSetAgent {
                kind_label,
                model_label,
            },
        }
    }

    pub(crate) fn save_reflect_api(host: String, model_name: String, is_replace: bool) -> Self {
        Self {
            action: PromptAction::CriticalSaveReflectApi,
            count: None,
            stored_title: None,
            detail: PromptDetail::ReflectSaveApi {
                host,
                model_name,
                is_replace,
            },
        }
    }

    pub(crate) fn test_reflect_engine(is_local_agent: bool, target_desc: String) -> Self {
        Self {
            action: PromptAction::TestReflectEngine,
            count: None,
            stored_title: None,
            detail: PromptDetail::ReflectTest {
                is_local_agent,
                target_desc,
            },
        }
    }

    pub(crate) fn grant_reflect_consent(
        sources: Vec<ReflectConsentPromptSource>,
        project_count: usize,
        include_backlog: bool,
    ) -> Self {
        Self {
            action: PromptAction::CriticalGrantReflectConsent,
            count: Some(project_count),
            stored_title: None,
            detail: PromptDetail::ReflectConsent {
                sources,
                project_count,
                include_backlog,
            },
        }
    }

    #[allow(clippy::too_many_lines)]
    pub(crate) fn render(&self) -> String {
        const MAX_PROMPT_DIR_CHARS: usize = 48;

        match (&self.action, &self.detail) {
            (
                PromptAction::CriticalRelaxAccess,
                PromptDetail::AccessRelax {
                    target_mode_label,
                    also_disable_terminal: true,
                },
            ) => {
                return format!(
                    "放宽 Agent 访问档位为「{target_mode_label}」并关闭「看正文前先验证」保护（命令行读取不再要求在终端里，客户端看正文不再先验证）"
                );
            }
            (
                PromptAction::CriticalRelaxAccess,
                PromptDetail::AccessRelax {
                    target_mode_label,
                    also_disable_terminal: false,
                },
            ) => return format!("放宽 Agent 访问档位为「{target_mode_label}」"),
            (PromptAction::EnableSource, PromptDetail::SourceEnable { source_name }) => {
                let name = sanitize_prompt_inline(source_name);
                return format!("启用对话来源「{name}」（会补上停用期间的对话）");
            }
            (
                PromptAction::SetSourceDir,
                PromptDetail::SourceSetDir {
                    source_name,
                    canonical_dir,
                },
            ) => {
                let name = sanitize_prompt_inline(source_name);
                let dir = sanitize_prompt_middle_ellipsis(canonical_dir, MAX_PROMPT_DIR_CHARS);
                return format!("修改对话来源「{name}」的目录为 {dir}");
            }
            (PromptAction::ResetSourceDir, PromptDetail::SourceResetDir { source_name }) => {
                let name = sanitize_prompt_inline(source_name);
                return format!("将对话来源「{name}」恢复为默认目录");
            }
            (
                PromptAction::DownloadBuiltinModel,
                PromptDetail::BuiltinModel {
                    model_name,
                    total_bytes,
                },
            ) => {
                let name = sanitize_prompt_inline(model_name);
                let size = format_bytes_human(*total_bytes);
                return format!("下载内置向量模型 {name}（{size}）");
            }
            (
                PromptAction::UseBuiltinModel,
                PromptDetail::BuiltinModel {
                    model_name,
                    total_bytes,
                },
            ) => {
                let name = sanitize_prompt_inline(model_name);
                let size = format_bytes_human(*total_bytes);
                return format!("启用内置向量模型 {name}（{size}）");
            }
            (
                PromptAction::CriticalSaveSecret,
                PromptDetail::RemoteProvider {
                    host,
                    model_name,
                    is_replace,
                },
            ) => {
                // Hostname is NEVER elided (§17.4).
                let safe_host = sanitize_prompt_inline(host);
                let safe_model = sanitize_prompt_inline(model_name);
                let verb = if *is_replace { "修改" } else { "保存" };
                return format!(
                    "{verb}在线向量供应商配置（主机：{safe_host}，模型：{safe_model}）"
                );
            }
            (
                PromptAction::CriticalGrantRemoteConsent,
                PromptDetail::RemoteConsent {
                    host,
                    model_name,
                    project_count,
                    include_events,
                },
            ) => {
                let safe_host = sanitize_prompt_inline(host);
                let safe_model = sanitize_prompt_inline(model_name);
                let scope = if *include_events {
                    "记忆与对话"
                } else {
                    "记忆"
                };
                return format!(
                    "同意向主机 {safe_host}（模型：{safe_model}）外发 {project_count} 个项目的{scope}"
                );
            }
            (
                PromptAction::CriticalEnableRemoteProvider,
                PromptDetail::RemoteProvider {
                    host, model_name, ..
                },
            ) => {
                let safe_host = sanitize_prompt_inline(host);
                let safe_model = sanitize_prompt_inline(model_name);
                return format!("切换到在线向量供应商（主机：{safe_host}，模型：{safe_model}）");
            }
            (
                PromptAction::CriticalHardDelete,
                PromptDetail::HardDelete {
                    target_kind,
                    target_label,
                    sessions,
                    events,
                    memories,
                },
            ) => {
                let safe_label = target_label
                    .as_deref()
                    .map(sanitize_prompt_title)
                    .filter(|s| !s.is_empty());
                let subject = match (target_kind, safe_label) {
                    (HardDeleteTargetKind::Memory, Some(title)) => {
                        format!("永久删除记忆「{title}」")
                    }
                    (HardDeleteTargetKind::Project, Some(name)) => {
                        format!("永久删除项目「{name}」")
                    }
                    (HardDeleteTargetKind::Memory, None) => "永久删除所选记忆".to_string(),
                    (HardDeleteTargetKind::Event, _) => "永久删除所选消息".to_string(),
                    (HardDeleteTargetKind::Session, _) => "永久删除所选对话".to_string(),
                    (HardDeleteTargetKind::Project, None) => "永久删除所选项目".to_string(),
                };
                return format!(
                    "{subject}（不可恢复：将删除 {sessions} 段对话、{events} 条消息、{memories} 条记忆）"
                );
            }
            (
                PromptAction::UndoSession,
                PromptDetail::UndoSession {
                    provider,
                    memories_to_change,
                },
            ) => {
                let safe_provider = sanitize_prompt_inline(provider);
                return format!("撤销 {safe_provider} 会话写入的 {memories_to_change} 条记忆");
            }
            (
                PromptAction::AssignReflectSource,
                PromptDetail::ReflectAssign {
                    source_label,
                    target_desc,
                    additional_party,
                },
            ) => match target_desc {
                Some(target) => {
                    let safe_target = sanitize_prompt_inline(target);
                    let extra = if *additional_party {
                        "（多一家会看到）"
                    } else {
                        ""
                    };
                    return format!("将「{source_label}」的后台整理交给 {safe_target}{extra}");
                }
                None => return format!("将「{source_label}」的后台整理设为不整理"),
            },
            (
                PromptAction::SetReflectAgent,
                PromptDetail::ReflectSetAgent {
                    kind_label,
                    model_label,
                },
            ) => match model_label {
                Some(model) => {
                    let safe_model = sanitize_prompt_inline(model);
                    return format!("将本机「{kind_label}」的后台整理模型设为 {safe_model}");
                }
                None => return format!("将本机「{kind_label}」的后台整理模型设为默认模型"),
            },
            (
                PromptAction::CriticalSaveReflectApi,
                PromptDetail::ReflectSaveApi {
                    host,
                    model_name,
                    is_replace,
                },
            ) => {
                // Hostname is NEVER elided (§17.4, §11.2).
                let safe_host = sanitize_prompt_inline(host);
                let safe_model = sanitize_prompt_inline(model_name);
                let verb = if *is_replace { "修改" } else { "保存" };
                return format!(
                    "{verb}后台整理自定义接口配置（主机：{safe_host}，模型：{safe_model}）"
                );
            }
            (
                PromptAction::TestReflectEngine,
                PromptDetail::ReflectTest {
                    is_local_agent,
                    target_desc,
                },
            ) => {
                if *is_local_agent {
                    let safe_prog =
                        sanitize_prompt_middle_ellipsis(target_desc, MAX_PROMPT_DIR_CHARS);
                    return format!(
                        "测试后台整理引擎：运行本机程序 {safe_prog}（仅发送内置样例对话）"
                    );
                }
                let safe_host = sanitize_prompt_inline(target_desc);
                return format!("测试后台整理引擎：连接主机 {safe_host}（仅发送内置样例对话）");
            }
            (
                PromptAction::CriticalGrantReflectConsent,
                PromptDetail::ReflectConsent {
                    sources,
                    project_count,
                    include_backlog,
                },
            ) => {
                let scope = if *include_backlog {
                    "包含以前的对话"
                } else {
                    "仅今后新对话"
                };
                let parts: Vec<String> = sources
                    .iter()
                    .map(|s| {
                        let safe_dest = sanitize_prompt_inline(&s.destination);
                        let safe_model = sanitize_prompt_inline(&s.model);
                        let extra = if s.additional_party {
                            "，多一家会看到"
                        } else {
                            ""
                        };
                        format!(
                            "{}→{}（模型：{}{extra}）",
                            s.source_label, safe_dest, safe_model
                        )
                    })
                    .collect();
                return format!(
                    "同意后台整理（{project_count} 个项目，{scope}）：{}",
                    parts.join("；")
                );
            }
            _ => {}
        }

        let base = match self.action {
            PromptAction::Approve => format!("批准 {} 条记忆", self.count.unwrap_or(1)),
            PromptAction::BatchApprove => format!("批量批准 {} 条记忆", self.count.unwrap_or(1)),
            PromptAction::BatchDismiss => format!("批量驳回 {} 条记忆", self.count.unwrap_or(1)),
            PromptAction::EditAndApprove => {
                format!("修改并批准 {} 条记忆", self.count.unwrap_or(1))
            }
            PromptAction::Dismiss => format!("驳回 {} 条记忆", self.count.unwrap_or(1)),
            PromptAction::DismissSession => "按会话批量驳回待审记忆".to_string(),
            PromptAction::Archive => format!("归档 {} 条记忆", self.count.unwrap_or(1)),
            PromptAction::DismissArchive => {
                format!("保留 {} 条记忆并取消归档提议", self.count.unwrap_or(1))
            }
            PromptAction::Revoke => format!("撤销 {} 条记忆的生效状态", self.count.unwrap_or(1)),
            PromptAction::Restore => format!("恢复 {} 条记忆", self.count.unwrap_or(1)),
            PromptAction::Pin => format!("锁定 {} 条记忆", self.count.unwrap_or(1)),
            PromptAction::Unpin => format!("解除锁定 {} 条记忆", self.count.unwrap_or(1)),
            PromptAction::UnlockRead => "查看记忆与对话内容".to_string(),
            PromptAction::EnableSource => "启用对话来源".to_string(),
            PromptAction::SetSourceDir => "修改对话来源目录".to_string(),
            PromptAction::ResetSourceDir => "恢复对话来源默认目录".to_string(),
            PromptAction::DownloadBuiltinModel => "下载内置向量模型".to_string(),
            PromptAction::UseBuiltinModel => "启用内置向量模型".to_string(),
            PromptAction::UndoSession => {
                format!("撤销会话写入的 {} 条记忆", self.count.unwrap_or(1))
            }
            PromptAction::CreateBackup => "立即创建本地记忆库备份".to_string(),
            PromptAction::AssignReflectSource => "修改后台整理来源配置".to_string(),
            PromptAction::SetReflectAgent => "修改后台整理本机 Agent 模型".to_string(),
            PromptAction::TestReflectEngine => "测试后台整理引擎（仅发送内置样例）".to_string(),
            PromptAction::RunReflectNow => "立即触发一轮后台整理".to_string(),
            PromptAction::CriticalHardDelete => {
                if let Some(n) = self.count {
                    format!("永久删除 {n} 项内容（不可恢复）")
                } else {
                    "永久删除所选内容（不可恢复）".to_string()
                }
            }
            PromptAction::CriticalRelaxAccess => "放宽 Agent 访问档位".to_string(),
            PromptAction::CriticalDisableRequireTerminal => {
                "关闭「看正文前先验证」保护（命令行读取不再要求在终端里，客户端看正文不再先验证）"
                    .to_string()
            }
            PromptAction::CriticalGrantRemoteConsent => "同意向在线向量服务外发内容".to_string(),
            PromptAction::CriticalEnableRemoteProvider => "切换到在线向量供应商".to_string(),
            PromptAction::CriticalSaveSecret => "保存在线向量服务密钥".to_string(),
            PromptAction::CriticalSaveReflectApi => "保存后台整理自定义接口配置".to_string(),
            PromptAction::CriticalGrantReflectConsent => "同意开启后台整理".to_string(),
        };

        if let Some(raw_title) = self.stored_title.as_deref() {
            let safe_title = sanitize_prompt_title(raw_title);
            if !safe_title.is_empty() {
                return format!("{base}（「{safe_title}」）");
            }
        }
        base
    }
}

/// Unforgeable single-use permit proving a `Mutate`-tier action passed the presence gate.
#[derive(Debug)]
pub struct MutatePermit {
    _private: (),
}

/// Unforgeable bounded permit for a batch of at most [`MAX_BATCH_APPROVE_ITEMS`] mutations.
#[derive(Debug)]
pub struct BatchMutatePermit {
    remaining: usize,
}

impl BatchMutatePermit {
    /// Mint one single-use [`MutatePermit`] from this batch allowance.
    pub(crate) fn take_one(&mut self) -> Option<MutatePermit> {
        if self.remaining == 0 {
            return None;
        }
        self.remaining -= 1;
        Some(MutatePermit { _private: () })
    }
}

/// Unforgeable single-use permit proving a `Critical`-tier action passed a fresh presence check.
#[derive(Debug)]
pub struct CriticalPermit {
    _private: (),
}

/// Unforgeable proof for a `Tighten`-tier action (no presence check required).
#[derive(Debug)]
pub struct TightenPermit {
    _private: (),
}

/// Unforgeable proof that content-reading access policy was checked before issuing a content read.
#[derive(Debug)]
pub struct ContentReadPermit {
    require_terminal: bool,
    _private: (),
}

impl ContentReadPermit {
    /// Internal reads performed while already holding a verified [`MutatePermit`].
    pub(crate) fn from_mutate(_permit: &MutatePermit) -> Self {
        Self {
            require_terminal: false,
            _private: (),
        }
    }

    /// Internal reads performed while already holding a verified [`BatchMutatePermit`].
    pub(crate) fn from_batch(_permit: &BatchMutatePermit) -> Self {
        Self {
            require_terminal: false,
            _private: (),
        }
    }
}

/// Current verification status exposed to the UI sidebar (§2.3, §11.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct PresenceStatusView {
    pub verified: bool,
    #[cfg_attr(test, ts(type = "number | null"))]
    pub expires_at: Option<i64>,
    #[cfg_attr(test, ts(type = "number"))]
    pub remaining_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PresenceFailure {
    Cancelled,
    Unavailable,
}

impl PresenceFailure {
    fn into_error(self) -> AppError {
        match self {
            Self::Cancelled => AppError::presence_cancelled(),
            Self::Unavailable => AppError::presence_unavailable(),
        }
    }
}

struct InFlightCheck {
    id: u64,
    epoch: u64,
    tx: watch::Sender<Option<Result<(), PresenceFailure>>>,
    rx: watch::Receiver<Option<Result<(), PresenceFailure>>>,
}

struct GateState {
    last_activity_ms: Option<i64>,
    epoch: u64,
    next_flight_id: u64,
    in_flight: Option<InFlightCheck>,
}

/// Thread-safe presence gate owning the 5-minute verification window and single-flight coordinator.
pub struct PresenceGate {
    checker: Arc<dyn PresenceCheck>,
    clock: Arc<dyn WallClock>,
    state: Arc<Mutex<GateState>>,
    epoch_tx: watch::Sender<u64>,
    purge_in_progress: Arc<AtomicBool>,
}

/// Cleanup guard ensuring any cancelled/dropped leader wakes all waiters as cancelled.
struct InFlightDropGuard {
    state: Arc<Mutex<GateState>>,
    flight_id: u64,
    tx: watch::Sender<Option<Result<(), PresenceFailure>>>,
    completed: bool,
}

impl Drop for InFlightDropGuard {
    fn drop(&mut self) {
        if !self.completed {
            let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if st
                .in_flight
                .as_ref()
                .is_some_and(|f| f.id == self.flight_id)
            {
                st.in_flight = None;
            }
            let _ = self.tx.send(Some(Err(PresenceFailure::Cancelled)));
        }
    }
}

impl PresenceGate {
    pub fn new(checker: Arc<dyn PresenceCheck>, clock: Arc<dyn WallClock>) -> Self {
        Self::with_purge_flag(checker, clock, Arc::new(AtomicBool::new(false)))
    }

    pub(crate) fn with_purge_flag(
        checker: Arc<dyn PresenceCheck>,
        clock: Arc<dyn WallClock>,
        purge_in_progress: Arc<AtomicBool>,
    ) -> Self {
        let (epoch_tx, _) = watch::channel(0u64);
        Self {
            checker,
            clock,
            state: Arc::new(Mutex::new(GateState {
                last_activity_ms: None,
                epoch: 0,
                next_flight_id: 1,
                in_flight: None,
            })),
            epoch_tx,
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

    /// Query current verification state without extending the 5-minute window (§2.3, §11.3).
    pub fn status(&self) -> PresenceStatusView {
        let now_ms = self.clock.now_ms();
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        match check_window_without_extending(&mut st, now_ms) {
            Some((expires_at, remaining_ms)) => PresenceStatusView {
                verified: true,
                expires_at: Some(expires_at),
                remaining_ms,
            },
            None => PresenceStatusView {
                verified: false,
                expires_at: None,
                remaining_ms: 0,
            },
        }
    }

    /// Check whether verified right now without extending the 5-minute window (§11.3).
    pub fn is_verified(&self) -> bool {
        self.status().verified
    }

    #[cfg(test)]
    pub(crate) fn in_flight_receiver_count(&self) -> usize {
        let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.in_flight
            .as_ref()
            .map_or(0, |flight| flight.tx.receiver_count())
    }

    /// Manually end verification immediately; any in-flight verification or waiting request
    /// fails as cancelled (§2.3, §11.3).
    pub fn end_verification(&self) {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.last_activity_ms = None;
        st.epoch = st.epoch.saturating_add(1);
        if let Some(flight) = st.in_flight.take() {
            let _ = flight.tx.send(Some(Err(PresenceFailure::Cancelled)));
        }
        // `send_replace` updates the stored value even when there are zero active receivers,
        // so subsequent `authorize_critical` subscribers always see the latest epoch.
        self.epoch_tx.send_replace(st.epoch);
    }

    /// Authorize a `Tighten`-tier action without prompting or touching verification state (§2.3).
    pub fn authorize_tighten(&self) -> TightenPermit {
        TightenPermit { _private: () }
    }

    /// Verify presence explicitly (e.g. to unlock reading when `require_terminal` is on).
    pub async fn verify_for_read_unlock(&self) -> Result<PresenceStatusView, AppError> {
        let _permit = self
            .authorize_mutate_internal(PromptSpec::action_only(PromptAction::UnlockRead))
            .await?;
        Ok(self.status())
    }

    /// Pre-check for content-bearing reads (§11.3). Does NOT extend the 5-minute window.
    pub(crate) fn begin_content_read(
        &self,
        require_terminal: bool,
    ) -> Result<ContentReadPermit, AppError> {
        if require_terminal && !self.is_verified() {
            return Err(AppError::presence_required());
        }
        Ok(ContentReadPermit {
            require_terminal,
            _private: (),
        })
    }

    /// Post-check before returning content from a read (§11.3). Discards content if verification
    /// expired, rolled back, or was manually ended mid-read. Consumes the permit by value so it
    /// cannot be reused after the read completes.
    #[allow(clippy::needless_pass_by_value)]
    pub(crate) fn finish_content_read(&self, permit: ContentReadPermit) -> Result<(), AppError> {
        if permit.require_terminal && !self.is_verified() {
            return Err(AppError::presence_required());
        }
        Ok(())
    }

    /// Authorize one `Mutate`-tier operation (§2.3, §11.3, §19.3).
    pub(crate) async fn authorize_mutate(
        &self,
        prompt: PromptSpec,
    ) -> Result<MutatePermit, AppError> {
        require_tier(&prompt, ActionTier::Mutate)?;
        self.ensure_no_purge_in_progress()?;
        self.authorize_mutate_internal(prompt).await
    }

    /// Authorize a bounded batch of `1..=20` `Mutate`-tier operations with a single verification (§11.3, §19.3).
    pub(crate) async fn authorize_mutate_batch(
        &self,
        prompt: PromptSpec,
        count: usize,
    ) -> Result<BatchMutatePermit, AppError> {
        require_tier(&prompt, ActionTier::Mutate)?;
        self.ensure_no_purge_in_progress()?;
        if count == 0 || count > MAX_BATCH_APPROVE_ITEMS {
            return Err(AppError::invalid_request(
                "批量批准一次必须选择 1 到 20 条记忆。",
            ));
        }
        let _permit = self.authorize_mutate_internal(prompt).await?;
        Ok(BatchMutatePermit { remaining: count })
    }

    /// Authorize a `Critical`-tier operation: ALWAYS runs a fresh verification, never reads or
    /// updates the 5-minute window, and fails if `end_verification()` runs mid-check (§2.3, §11.3, §19.3).
    pub(crate) async fn authorize_critical(
        &self,
        prompt: PromptSpec,
    ) -> Result<CriticalPermit, AppError> {
        require_tier(&prompt, ActionTier::Critical)?;
        self.ensure_no_purge_in_progress()?;
        let rendered = prompt.render();

        let (my_epoch, mut epoch_rx) = {
            let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let mut rx = self.epoch_tx.subscribe();
            let _ = *rx.borrow_and_update();
            (st.epoch, rx)
        };

        let outcome = tokio::select! {
            biased;
            () = async {
                loop {
                    if *epoch_rx.borrow() != my_epoch {
                        break;
                    }
                    if epoch_rx.changed().await.is_err() {
                        std::future::pending::<()>().await;
                    }
                }
            } => PresenceOutcome::Cancelled,
            res = self.checker.verify(&rendered) => res,
        };

        match outcome {
            PresenceOutcome::Verified => {
                let current_epoch = self
                    .state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .epoch;
                if current_epoch != my_epoch {
                    return Err(AppError::presence_cancelled());
                }
                Ok(CriticalPermit { _private: () })
            }
            PresenceOutcome::Cancelled => Err(AppError::presence_cancelled()),
            PresenceOutcome::Unavailable => Err(AppError::presence_unavailable()),
        }
    }

    #[allow(clippy::too_many_lines)]
    async fn authorize_mutate_internal(
        &self,
        prompt: PromptSpec,
    ) -> Result<MutatePermit, AppError> {
        enum Decision {
            Immediate,
            Wait(watch::Receiver<Option<Result<(), PresenceFailure>>>, u64),
            Lead {
                flight_id: u64,
                epoch: u64,
                tx: watch::Sender<Option<Result<(), PresenceFailure>>>,
                rx: watch::Receiver<Option<Result<(), PresenceFailure>>>,
            },
        }

        let decision = {
            let now_ms = self.clock.now_ms();
            let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if check_window_without_extending(&mut st, now_ms).is_some() {
                st.last_activity_ms = Some(now_ms);
                Decision::Immediate
            } else if let Some(flight) = st.in_flight.as_ref() {
                Decision::Wait(flight.rx.clone(), flight.epoch)
            } else {
                let flight_id = st.next_flight_id;
                st.next_flight_id = st.next_flight_id.saturating_add(1);
                let epoch = st.epoch;
                let (tx, rx) = watch::channel(None);
                st.in_flight = Some(InFlightCheck {
                    id: flight_id,
                    epoch,
                    tx: tx.clone(),
                    rx: rx.clone(),
                });
                Decision::Lead {
                    flight_id,
                    epoch,
                    tx,
                    rx,
                }
            }
        };

        match decision {
            Decision::Immediate => Ok(MutatePermit { _private: () }),
            Decision::Wait(mut rx, flight_epoch) => {
                let outcome = wait_for_flight(&mut rx).await;
                match outcome {
                    Ok(()) => {
                        let now_ms = self.clock.now_ms();
                        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                        if st.epoch != flight_epoch {
                            return Err(AppError::presence_cancelled());
                        }
                        if check_window_without_extending(&mut st, now_ms).is_none() {
                            return Err(AppError::presence_cancelled());
                        }
                        st.last_activity_ms = Some(now_ms);
                        Ok(MutatePermit { _private: () })
                    }
                    Err(failure) => Err(failure.into_error()),
                }
            }
            Decision::Lead {
                flight_id,
                epoch,
                tx,
                mut rx,
            } => {
                let mut guard = InFlightDropGuard {
                    state: Arc::clone(&self.state),
                    flight_id,
                    tx: tx.clone(),
                    completed: false,
                };
                let rendered = prompt.render();

                let outcome = tokio::select! {
                    biased;
                    cancelled = wait_for_flight(&mut rx) => match cancelled {
                        Err(PresenceFailure::Unavailable) => PresenceOutcome::Unavailable,
                        _ => PresenceOutcome::Cancelled,
                    },
                    res = self.checker.verify(&rendered) => res,
                };

                let finished_at_ms = self.clock.now_ms();
                let result = {
                    let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                    if st.in_flight.as_ref().is_some_and(|f| f.id == flight_id) {
                        st.in_flight = None;
                    }
                    match outcome {
                        PresenceOutcome::Verified if st.epoch == epoch => {
                            // Timer starts at the exact instant verification succeeds (§11.3).
                            st.last_activity_ms = Some(finished_at_ms);
                            Ok(())
                        }
                        PresenceOutcome::Verified | PresenceOutcome::Cancelled => {
                            Err(PresenceFailure::Cancelled)
                        }
                        PresenceOutcome::Unavailable => Err(PresenceFailure::Unavailable),
                    }
                };

                guard.completed = true;
                let _ = tx.send(Some(result));

                match result {
                    Ok(()) => Ok(MutatePermit { _private: () }),
                    Err(failure) => Err(failure.into_error()),
                }
            }
        }
    }
}

/// Refuse, in every build profile, to authorize an action through the wrong tier's entry point: a
/// critical action must never ride on the 5-minute window (§2.3).
fn require_tier(prompt: &PromptSpec, expected: ActionTier) -> Result<(), AppError> {
    if prompt.action.tier() == expected {
        Ok(())
    } else {
        Err(AppError::invalid_request("操作类别与验证方式不符。"))
    }
}

async fn wait_for_flight(
    rx: &mut watch::Receiver<Option<Result<(), PresenceFailure>>>,
) -> Result<(), PresenceFailure> {
    loop {
        if let Some(outcome) = *rx.borrow() {
            return outcome;
        }
        if rx.changed().await.is_err() {
            return Err(PresenceFailure::Cancelled);
        }
    }
}

/// Check if `st.last_activity_ms` is valid at `now_ms` (strictly within 5 minutes, no clock
/// rollback). Clears `st.last_activity_ms` on expiry or rollback so a later clock jump cannot
/// resurrect an expired session. Never extends `last_activity_ms`.
fn check_window_without_extending(st: &mut GateState, now_ms: i64) -> Option<(i64, i64)> {
    let prev = st.last_activity_ms?;
    let elapsed = now_ms.checked_sub(prev)?;
    if !(0..PRESENCE_WINDOW_MS).contains(&elapsed) {
        st.last_activity_ms = None;
        return None;
    }
    let expires_at = prev.saturating_add(PRESENCE_WINDOW_MS);
    let remaining_ms = PRESENCE_WINDOW_MS - elapsed;
    Some((expires_at, remaining_ms))
}
