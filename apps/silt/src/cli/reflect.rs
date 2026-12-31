//! Background reflection CLI (`silt reflect`, `docs/REFLECT_PLAN.md` §10.6).

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use clap::{Args, Subcommand};
use siltbed_api::ApiError;
use siltbed_api::scene::collect;
use siltbed_core::api::human::{
    HumanReflectConsentSetRequest, HumanReflectConsentSetSource, HumanReflectPreviewRequest,
    HumanReflectRequest, ReflectStatus, ReflectWorkerState,
};
use siltbed_core::ids::ProjectId;
use siltbed_core::model::SourceProvider;
use siltbed_core::paths::SiltbedPaths;
use siltbed_embed::secrets;
use siltbed_reflect::config::{self, ConfiguredEngine, ReflectChoice, ReflectEngineConfig};
use siltbed_reflect::probe::{ReflectVendorHomes, run_sample_probe_with_control};
use siltbed_reflect::process::check_program_executable;
use siltbed_reflect::{ConfiguredReflectEngine, ReflectCallControl, ReflectRuntimePaths};
use siltbed_store::probe_reflect_consent;

use crate::cli::format::{format_ts, human_client, is_route_not_found, report_api_error};
use crate::cli::reflect_json::{
    AddReflectApiArgs, run_add_api_cmd, run_assign_cmd, run_engines_json, run_set_agent_cmd,
    run_test_json,
};
use crate::cli::terminal;

const MAX_CONFIG_FILE_BYTES: u64 = 256 * 1024;
const TEST_REFLECT_DEADLINE: Duration = Duration::from_secs(180);

#[derive(Debug, Args)]
pub struct ReflectArgs {
    #[command(subcommand)]
    pub command: ReflectSubcommand,
}

impl ReflectArgs {
    /// Returns `true` when the invocation requests `--json` structured stdout with silent stderr.
    pub const fn is_json(&self) -> bool {
        matches!(
            self.command,
            ReflectSubcommand::Engines { json: true }
                | ReflectSubcommand::Test { json: true, .. }
                | ReflectSubcommand::SetAgent { json: true, .. }
                | ReflectSubcommand::AddApi { json: true, .. }
                | ReflectSubcommand::Assign { json: true, .. }
        )
    }
}

#[derive(Debug, Subcommand)]
pub enum ReflectSubcommand {
    /// 查看守护进程的后台整理状态、同意范围、今日进度、批准率与暂停原因。
    Status,
    /// 列出 config.toml 中的整理引擎配置，并检查本机程序是否存在且可执行（不运行它）。
    Engines {
        /// 以 JSON 行输出（给客户端使用，stderr 不输出任何内容）。
        #[arg(long)]
        json: bool,
    },
    /// 写入或更新本机 Agent 引擎配置（claude-code 或 codex；只写配置，不同意、不运行、不联网）。
    #[command(name = "set-agent")]
    SetAgent {
        /// 本机 Agent 种类：`claude-code` 或 `codex`。
        kind: String,
        /// 本机程序绝对路径（省略时保留已有配置或使用自动探测到的路径）。
        #[arg(long, allow_hyphen_values = true)]
        program: Option<String>,
        /// 指定模型名称（省略时使用该程序自己的默认模型）。
        #[arg(long, allow_hyphen_values = true)]
        model: Option<String>,
        /// 以 JSON 行输出结果（stderr 不输出任何内容）。
        #[arg(long)]
        json: bool,
    },
    /// 添加或更新自定义 `OpenAI` 兼容对话接口配置（只写配置，不同意、不运行、不联网）。
    #[command(name = "add-api")]
    AddApi {
        /// 引擎名称（仅允许 [A-Za-z0-9_-]{1,64}，不能为 `none`）。
        name: String,
        /// `OpenAI` 兼容接口地址（例如 `https://api.example.com/v1` 或本机回环地址）。
        #[arg(long = "base-url", allow_hyphen_values = true)]
        base_url: String,
        /// 模型名称。
        #[arg(long, allow_hyphen_values = true)]
        model: String,
        /// 接口是否支持 `response_format` JSON Schema 限定格式。
        #[arg(long = "json-schema")]
        json_schema: bool,
        /// 从标准输入读取一行 API 密钥并保存到 `<root>/secrets/`。
        #[arg(long = "key-stdin")]
        key_stdin: bool,
        /// 允许更新已有的自定义接口配置（保留注释与其他配置；换主机必须重新提供密钥）。
        #[arg(long)]
        replace: bool,
        /// 以 JSON 行输出结果（stderr 不输出任何内容）。
        #[arg(long)]
        json: bool,
    },
    /// 为某个对话来源指定后台整理引擎或取消分配（`none`；只写配置，不同意、不运行、不联网）。
    Assign {
        /// 对话来源：`claude-code`、`codex` 或 `antigravity`。
        source: String,
        /// 引擎名称，或 `none` 表示不整理该来源。
        engine: String,
        /// 仅当目标引擎的 `engine_id` 与该值一致时才写入，否则返回 `config_changed`。
        #[arg(long = "expect-engine-id", allow_hyphen_values = true)]
        expect_engine_id: Option<String>,
        /// 以 JSON 行输出结果（stderr 不输出任何内容）。
        #[arg(long)]
        json: bool,
    },
    /// 不经守护进程、不读数据库：仅发送写死在代码里的样例测试指定引擎。
    Test {
        /// config.toml 中 `[reflect.engines.<名称>]` 的引擎名称。
        name: String,
        /// 仅当目标引擎的 `engine_id` 与该值一致时才运行，否则返回 `config_changed`。
        #[arg(long = "expect-engine-id", allow_hyphen_values = true)]
        expect_engine_id: Option<String>,
        /// 以 JSON 行输出结果（不再询问确认，stderr 不输出任何内容）。
        #[arg(long)]
        json: bool,
    },
    /// 在交互终端确认并授予后台整理同意（整份替换，不提供跳过确认参数）。
    Allow {
        /// 要放行的对话来源（可重复指定，如 `claude-code`、`codex`、`antigravity`；省略时使用当前配置中的全部来源）。
        #[arg(long = "source", value_name = "SOURCE")]
        sources: Vec<String>,
        /// 要放行的项目 ID（可重复指定；省略时仅针对当前目录所属项目）。
        #[arg(long = "project", value_name = "PROJECT_ID")]
        projects: Vec<String>,
        /// 连同同意之前的历史对话一起整理（默认仅整理同意之后新产生的对话）。
        #[arg(long = "include-past")]
        include_past: bool,
    },
    /// 撤销后台整理同意（随时可用，不需要交互终端，在 human-only 下也可用）。
    Revoke,
    /// 清除暂停状态并立即触发一轮后台整理（仍受每日上限、待审上限与同意约束）。
    Run,
}

pub async fn run_reflect(paths: &SiltbedPaths, args: ReflectArgs) -> ExitCode {
    match args.command {
        ReflectSubcommand::Status => run_status(paths).await,
        ReflectSubcommand::Engines { json: true } => run_engines_json(paths),
        ReflectSubcommand::Engines { json: false } => run_engines(paths),
        ReflectSubcommand::SetAgent {
            kind,
            program,
            model,
            json,
        } => run_set_agent_cmd(paths, &kind, program.as_deref(), model.as_deref(), json).await,
        ReflectSubcommand::AddApi {
            name,
            base_url,
            model,
            json_schema,
            key_stdin,
            replace,
            json,
        } => {
            run_add_api_cmd(
                paths,
                &AddReflectApiArgs {
                    name: &name,
                    base_url: &base_url,
                    model: &model,
                    json_schema,
                    key_stdin,
                    replace,
                    json,
                },
            )
            .await
        }
        ReflectSubcommand::Assign {
            source,
            engine,
            expect_engine_id,
            json,
        } => run_assign_cmd(paths, &source, &engine, expect_engine_id.as_deref(), json).await,
        ReflectSubcommand::Test {
            name,
            expect_engine_id,
            json: true,
        } => run_test_json(paths, &name, expect_engine_id.as_deref()).await,
        ReflectSubcommand::Test {
            name,
            expect_engine_id,
            json: false,
        } => run_test(paths, &name, expect_engine_id.as_deref()).await,
        ReflectSubcommand::Allow {
            sources,
            projects,
            include_past,
        } => run_allow(paths, &sources, &projects, include_past).await,
        ReflectSubcommand::Revoke => run_revoke(paths).await,
        ReflectSubcommand::Run => run_trigger(paths).await,
    }
}

/// Human-readable Chinese description for fixed reflect error codes (§10.4, §10.6).
pub fn describe_reflect_error(code: &str) -> &'static str {
    match code {
        "program_missing" => "找不到指定的程序，或文件不可执行",
        "program_unsupported" => "这个版本的程序不支持所需的参数，请更新",
        "not_logged_in" => "本机 Agent 尚未登录，请先完成登录",
        "rate_limited" => "触发了速率或额度限制，稍后自动重试",
        "timeout" => "调用超时",
        "exit_failed" => "程序非正常退出",
        "bad_output" => "模型返回的内容不符合要求格式",
        "cancelled" => "本次整理已取消",
        "session_left_behind" => "检测到整理过程留下了会话文件，已暂停该引擎以防循环采集",
        "session_check_incomplete" => "没能确认有没有留下会话记录，先暂停该引擎",
        "http_unauthorized" => "接口鉴权失败，请检查 API 密钥",
        "http_rate_limited" => "接口触发限流，稍后自动重试",
        "http_rejected" => "接口拒绝了请求，请检查模型或参数配置",
        "http_server_error" => "接口服务端报错，稍后自动重试",
        "http_redirect" => "接口尝试重定向（出于安全限制已拒绝）",
        "connection_failed" => "无法连接到接口主机",
        "tls_error" => "TLS 证书校验失败",
        "bad_response" => "接口返回体无效或超出大小上限",
        "api_key_missing" => "找不到或无法读取 API 密钥文件",
        "reflect_engine_mismatch" => "守护进程当前配置已变化，请重新查看后再确认同意",
        "consent_changed" => "后台整理同意状态在别处发生了变化，请重新运行命令核对后再确认",
        _ => "发生未知错误",
    }
}

pub(crate) fn describe_config_reason(reason: &str) -> &'static str {
    match reason {
        "invalid_toml" => "config.toml 语法错误",
        "unsupported_version" => "不支持的配置文件版本",
        "invalid_reflect_section" => "[reflect] 配置段格式错误",
        "invalid_reflect_engines_section" => "[reflect.engines] 配置段格式错误",
        "unknown_reflect_key" => "[reflect] 中存在未知的来源键",
        "invalid_engine_name" => "引擎名称格式无效",
        "name_reserved" => "引擎名称为保留字，不能使用",
        "engine_exists" => "已存在同名引擎配置",
        "engine_not_api" => "同名引擎不是自定义接口，无法覆盖",
        "no_available_engine_name" => "没有可用的引擎名称",
        "missing_reflect_engine" => "引用的引擎未在 [reflect.engines.*] 中定义",
        "invalid_reflect_engine" => "引擎配置表格式无效",
        "missing_kind" => "缺少引擎类型 kind",
        "unsupported_kind" => "不支持的引擎类型 kind",
        "missing_program" => "缺少本机程序路径 program",
        "invalid_program" => "程序路径必须是合法的绝对路径",
        "program_missing" => "找不到指定的本机程序，或文件不可执行",
        "missing_base_url" => "缺少接口地址 base_url",
        "insecure_base_url" => "非本机接口地址必须使用 https://",
        "invalid_base_url" => "接口地址 base_url 格式无效",
        "missing_model" => "缺少模型名称 model",
        "invalid_model" => "模型名称格式无效",
        "invalid_api_key" => "api_key 必须使用 file:<名称> 格式",
        "key_required" => "接口地址换了主机，请重新提供密钥",
        "key_in_use" => "该密钥文件已被其他配置引用，拒绝覆盖",
        "invalid_json_schema" => "json_schema 必须是布尔值",
        "unknown_engine_key" => "引擎配置中存在未知字段",
        "config_changed" => "引擎配置已发生变化，请刷新后再试",
        "config_unreadable" => "无法读取 config.toml",
        "config_too_large" => "config.toml 超过大小上限",
        _ => "配置无效",
    }
}

async fn run_status(paths: &SiltbedPaths) -> ExitCode {
    let client = human_client(paths);
    let resp = match client.reflect(&HumanReflectRequest::default()).await {
        Ok(r) => r,
        Err(err) => return report_reflect_route_error(&err),
    };
    print_reflect_status(&resp.status);
    ExitCode::SUCCESS
}

fn print_reflect_status(st: &ReflectStatus) {
    terminal::println(&format!("状态：        {}", format_worker_state(&st.state)));
    match &st.consent {
        Some(c) => {
            terminal::println(&format!(
                "同意状态：    已同意（revision={}，时间={}，包含历史={}，放行项目={} 个）",
                c.revision,
                format_ts(c.granted_at),
                if c.include_backlog { "是" } else { "否" },
                c.allowed_projects.len()
            ));
        }
        None => {
            terminal::println(&format!(
                "同意状态：    未同意（revision={}）",
                st.consent_revision
            ));
        }
    }

    if !st.sources.is_empty() {
        terminal::println("来源与引擎：");
        for s in &st.sources {
            let consent_note = if s.consented {
                "已同意"
            } else if s.consent_mismatch {
                "配置已变更，需重新同意"
            } else {
                "未同意"
            };
            let party_note = if s.additional_party {
                " [多一家会看到]"
            } else {
                ""
            };
            let pause_note = match (&s.pause_reason, s.retry_at_ms) {
                (Some(code), Some(until)) => format!(
                    " | 已暂停（{}：{}，下次重试：{}）",
                    terminal::sanitize_inline(code),
                    describe_reflect_error(code),
                    format_ts(until)
                ),
                (Some(code), None) => format!(
                    " | 已暂停（{}：{}）",
                    terminal::sanitize_inline(code),
                    describe_reflect_error(code)
                ),
                (None, _) => String::new(),
            };
            terminal::println(&format!(
                "  {:<12} -> {} ({}, 目标={}, 模型={}) [{}]{}{}",
                s.provider.cli_name(),
                terminal::sanitize_inline(&s.engine_name),
                s.engine_kind.as_str(),
                terminal::sanitize_inline(&s.destination),
                terminal::sanitize_inline(&s.model),
                consent_note,
                party_note,
                pause_note
            ));
        }
    }

    terminal::println(&format!(
        "今日进度：    {}/{} 个会话",
        st.reflected_today, st.daily_limit
    ));
    terminal::println(&format!(
        "等待整理：    {} 个会话（新会话 {}，历史 {}）",
        st.waiting_sessions, st.waiting_new_sessions, st.waiting_backlog_sessions
    ));
    terminal::println(&format!(
        "待审提议：    {}/{} 条",
        st.pending_proposals, st.pending_limit
    ));
    let rate_str = match st.approval_rate {
        Some(rate) => format!("{:.0}%", rate * 100.0),
        None => "暂无已审记录".to_owned(),
    };
    terminal::println(&format!(
        "审批统计：    已批准 {}，已驳回 {}，总计 {}，批准率 {}",
        st.approved_proposals, st.dismissed_proposals, st.total_proposals, rate_str
    ));
    if st.blocked_sessions > 0 || st.failed_sessions > 0 {
        terminal::println(&format!(
            "其他会话：    已屏蔽 {}，曾失败 {}",
            st.blocked_sessions, st.failed_sessions
        ));
    }
}

fn format_worker_state(state: &ReflectWorkerState) -> String {
    match state {
        ReflectWorkerState::Off => "未开启".to_owned(),
        ReflectWorkerState::ConfigInvalid { reason } => format!(
            "配置无效（{}：{}）",
            terminal::sanitize_inline(reason),
            describe_config_reason(reason)
        ),
        ReflectWorkerState::AwaitingConsent => "等待同意（未运行任何进程或连接）".to_owned(),
        ReflectWorkerState::ConsentMismatch => {
            "配置与已保存的同意不一致，需重新运行 `silt reflect allow`".to_owned()
        }
        ReflectWorkerState::HumanOnly => "已暂停（当前访问档位为 human-only）".to_owned(),
        ReflectWorkerState::PausedPendingLimit => {
            "已暂停（待审后台提议已达上限，请先审批部分提议）".to_owned()
        }
        ReflectWorkerState::PausedDailyLimit { retry_at_ms } => match retry_at_ms {
            Some(at) => format!("已暂停（今日整理已达上限，下次重试：{}）", format_ts(*at)),
            None => "已暂停（今日整理已达上限）".to_owned(),
        },
        ReflectWorkerState::Paused {
            reason,
            retry_at_ms,
        } => {
            let desc = describe_reflect_error(reason);
            let safe_code = terminal::sanitize_inline(reason);
            match retry_at_ms {
                Some(at) => format!(
                    "已暂停（{safe_code}：{desc}，下次重试：{}）",
                    format_ts(*at)
                ),
                None => format!("已暂停（{safe_code}：{desc}）"),
            }
        }
        ReflectWorkerState::Running => "整理中".to_owned(),
        ReflectWorkerState::Idle => "就绪（空闲）".to_owned(),
    }
}

#[allow(clippy::too_many_lines)]
fn run_engines(paths: &SiltbedPaths) -> ExitCode {
    let text = match read_config_text_optional(paths) {
        Ok(Some(t)) => t,
        Ok(None) => {
            terminal::println("尚未配置 `[reflect.engines.*]`（config.toml 不存在）。");
            return ExitCode::SUCCESS;
        }
        Err(msg) => {
            terminal::eprintln(&format!("错误：{msg}"));
            return ExitCode::FAILURE;
        }
    };

    let engines = match config::list_engines(&text) {
        Ok(list) => list,
        Err(err) => {
            terminal::eprintln(&format!("错误：解析 config.toml 失败（{err}）。"));
            return ExitCode::FAILURE;
        }
    };

    let assignments = config::source_engine_names(&text).unwrap_or_default();
    let mut used_by: BTreeMap<String, Vec<&'static str>> = BTreeMap::new();
    for (provider, eng_name) in &assignments {
        used_by
            .entry(eng_name.clone())
            .or_default()
            .push(provider.cli_name());
    }

    if engines.is_empty() {
        terminal::println("未在 config.toml 中找到 `[reflect.engines.*]` 定义。");
    } else {
        terminal::println("后台整理引擎（config.toml）：");
        for entry in &engines {
            let assigned = used_by.get(entry.name()).map_or_else(
                || "未分配来源".to_owned(),
                |v| format!("来源={}", v.join(",")),
            );
            match entry {
                ConfiguredEngine::Valid(cfg) => {
                    let safe_name = terminal::sanitize_inline(cfg.name());
                    let safe_model = terminal::sanitize_inline(cfg.effective_model());
                    match cfg {
                        ReflectEngineConfig::ClaudeCode(local)
                        | ReflectEngineConfig::Codex(local) => {
                            let avail =
                                if check_program_executable(Path::new(&local.program)).is_ok() {
                                    "可用"
                                } else {
                                    "缺失或不可执行"
                                };
                            terminal::println(&format!(
                                "  {:<16} {:<18} 模型={:<12} 程序={} [{}] ({})",
                                safe_name,
                                cfg.kind().as_str(),
                                safe_model,
                                terminal::sanitize_inline(&local.program),
                                avail,
                                assigned
                            ));
                        }
                        ReflectEngineConfig::OpenAiCompatible(http) => {
                            let key_state = match http.api_key_name.as_deref() {
                                None => "无密钥".to_owned(),
                                Some(key_name) => {
                                    if secrets::read_secret(&paths.secrets_dir(), key_name).is_ok()
                                    {
                                        format!("密钥({})可用", terminal::sanitize_inline(key_name))
                                    } else {
                                        format!(
                                            "密钥({})缺失或无效",
                                            terminal::sanitize_inline(key_name)
                                        )
                                    }
                                }
                            };
                            let schema_flag = if http.json_schema {
                                "json_schema"
                            } else {
                                "prompt"
                            };
                            terminal::println(&format!(
                                "  {:<16} {:<18} 模型={:<12} 主机={} [{}, {}] ({})",
                                safe_name,
                                cfg.kind().as_str(),
                                safe_model,
                                terminal::sanitize_inline(&http.host),
                                key_state,
                                schema_flag,
                                assigned
                            ));
                        }
                    }
                }
                ConfiguredEngine::Invalid { name, reason } => {
                    terminal::println(&format!(
                        "  {:<16} 配置无效（{}：{}） ({})",
                        terminal::sanitize_inline(name),
                        reason,
                        describe_config_reason(reason),
                        assigned
                    ));
                }
            }
        }
    }

    if let ReflectChoice::Invalid { reason } = config::parse(&text) {
        terminal::eprintln(&format!(
            "提示：当前 `[reflect]` 配置整体无效（{}：{}）。",
            reason,
            describe_config_reason(reason)
        ));
    }

    ExitCode::SUCCESS
}

pub(crate) struct SampleTestOutcome {
    pub(crate) elapsed_ms: u64,
    pub(crate) proposals: usize,
    pub(crate) dropped: usize,
}

/// Run the hardcoded sample reflection test against `cfg` without touching `store.db` or the
/// daemon, returning fixed error codes on failure (§10.6, §11.1).
///
/// Installs `SIGINT`, `SIGTERM`, and `SIGHUP` handlers so receiving any termination signal sets
/// the cancellation flag and waits for `run_sample_probe` to kill the child's entire `setsid()`
/// process group and remove `<root>/run/reflect/r-*` before `silt` exits. When
/// `watch_parent_death` is `true` (`--json` mode), also cancels if the parent process dies
/// (`ppid == 1` or reparented).
pub(crate) async fn execute_sample_test(
    paths: &SiltbedPaths,
    cfg: ReflectEngineConfig,
    watch_parent_death: bool,
) -> Result<SampleTestOutcome, &'static str> {
    #[cfg(unix)]
    let initial_ppid = std::os::unix::process::parent_id();
    #[cfg(unix)]
    if watch_parent_death && initial_ppid <= 1 {
        return Err("cancelled");
    }

    #[cfg(unix)]
    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()).ok();
    #[cfg(unix)]
    let mut sigterm =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
    #[cfg(unix)]
    let mut sighup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()).ok();

    let vendor_homes = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .map(|home| ReflectVendorHomes {
            claude: Some(home.join(".claude")),
            codex: Some(home.join(".codex")),
        })
        .unwrap_or_default();
    let runtime = ReflectRuntimePaths::from_siltbed_paths(paths).with_vendor_homes(vendor_homes);
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_for_engine = Arc::clone(&cancel);

    let mut task = tokio::task::spawn_blocking(move || {
        let engine = ConfiguredReflectEngine::new(cfg, runtime);
        let started = Instant::now();
        let control = ReflectCallControl::new(Arc::clone(&cancel_for_engine))
            .with_leftover_cancel(Some(Arc::clone(&cancel_for_engine)));
        let outcome =
            run_sample_probe_with_control(&engine, started + TEST_REFLECT_DEADLINE, &control)
                .map_err(|err| err.code())?;
        let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        Ok(SampleTestOutcome {
            elapsed_ms,
            proposals: outcome.proposals.len(),
            dropped: outcome.dropped.total(),
        })
    });

    #[cfg(unix)]
    let cancel_watcher = async {
        let mut ppid_tick = tokio::time::interval(Duration::from_millis(50));
        ppid_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                () = recv_unix_signal(sigint.as_mut()) => break,
                () = recv_unix_signal(sigterm.as_mut()) => break,
                () = recv_unix_signal(sighup.as_mut()) => break,
                _ = ppid_tick.tick(), if watch_parent_death => {
                    let cur = std::os::unix::process::parent_id();
                    if cur <= 1 || cur != initial_ppid {
                        break;
                    }
                }
            }
        }
    };
    #[cfg(not(unix))]
    let cancel_watcher = async {
        let _ = watch_parent_death;
        let _ = tokio::signal::ctrl_c().await;
    };

    tokio::select! {
        res = &mut task => res.map_err(|_| "exit_failed")?,
        () = cancel_watcher => {
            cancel.store(true, std::sync::atomic::Ordering::SeqCst);
            // Always wait for `run_sample_probe` to terminate the setsid child group and
            // drop `WorkDirGuard` before exiting `silt`.
            let _ = task.await;
            Err("cancelled")
        }
    }
}

#[cfg(unix)]
async fn recv_unix_signal(sig: Option<&mut tokio::signal::unix::Signal>) {
    match sig {
        Some(s) => {
            let _ = s.recv().await;
        }
        None => std::future::pending::<()>().await,
    }
}

#[allow(clippy::too_many_lines)]
async fn run_test(
    paths: &SiltbedPaths,
    engine_name: &str,
    expect_engine_id: Option<&str>,
) -> ExitCode {
    let text = match read_config_text_optional(paths) {
        Ok(Some(t)) => t,
        Ok(None) => {
            terminal::eprintln("错误：未找到 config.toml。");
            return ExitCode::FAILURE;
        }
        Err(msg) => {
            terminal::eprintln(&format!("错误：{msg}"));
            return ExitCode::FAILURE;
        }
    };

    let cfg = match config::parse_engine(&text, engine_name) {
        Ok(Some(ConfiguredEngine::Valid(cfg))) => cfg,
        Ok(Some(ConfiguredEngine::Invalid { reason, .. })) => {
            terminal::eprintln(&format!(
                "错误：引擎 `{}` 配置无效（{}：{}）。",
                terminal::sanitize_inline(engine_name),
                reason,
                describe_config_reason(reason)
            ));
            return ExitCode::FAILURE;
        }
        Ok(None) => {
            terminal::eprintln(&format!(
                "错误：未在 config.toml 中找到引擎 `{}`。",
                terminal::sanitize_inline(engine_name)
            ));
            return ExitCode::FAILURE;
        }
        Err(err) => {
            terminal::eprintln(&format!("错误：解析 config.toml 失败（{err}）。"));
            return ExitCode::FAILURE;
        }
    };

    if let Some(expected) = expect_engine_id
        && cfg.engine_id() != expected
    {
        terminal::eprintln("错误：引擎配置已发生变化，请刷新后再试。");
        return ExitCode::FAILURE;
    }

    let safe_name = terminal::sanitize_inline(cfg.name());
    let safe_model = terminal::sanitize_inline(cfg.effective_model());
    match &cfg {
        ReflectEngineConfig::ClaudeCode(local) | ReflectEngineConfig::Codex(local) => {
            terminal::println(&format!(
                "将运行本机程序 {}（引擎 `{}`，种类 {}，模型 {}）。",
                terminal::sanitize_inline(&local.program),
                safe_name,
                cfg.kind().as_str(),
                safe_model
            ));
        }
        ReflectEngineConfig::OpenAiCompatible(http) => {
            terminal::println(&format!(
                "将连接主机 {}（引擎 `{}`，模型 {}）。",
                terminal::sanitize_inline(&http.host),
                safe_name,
                safe_model
            ));
        }
    }
    terminal::println(
        "本次测试仅发送写死在代码里的样例对话，不经过守护进程，不读取数据库，不发送任何真实对话。",
    );

    match terminal::confirm_yes("确认继续运行样例测试？") {
        Ok(true) => {}
        Ok(false) => {
            terminal::println("已取消，未运行任何程序或连接。");
            return ExitCode::FAILURE;
        }
        Err(err) => {
            terminal::eprintln(&format!("错误：读取确认输入失败（{}）。", err.kind()));
            return ExitCode::FAILURE;
        }
    }

    match execute_sample_test(paths, cfg, false).await {
        Ok(outcome) => {
            terminal::println(&format!(
                "测试通过：耗时 {} ms，解析出 {} 条有效提议（丢弃 {} 条）。",
                outcome.elapsed_ms, outcome.proposals, outcome.dropped
            ));
            ExitCode::SUCCESS
        }
        Err(code) => {
            terminal::eprintln(&format!(
                "测试失败（{code}）：{}",
                describe_reflect_error(code)
            ));
            ExitCode::FAILURE
        }
    }
}

#[allow(clippy::too_many_lines)]
async fn run_allow(
    paths: &SiltbedPaths,
    raw_sources: &[String],
    projects: &[String],
    include_past: bool,
) -> ExitCode {
    if terminal::require_interactive().is_err() {
        return ExitCode::FAILURE;
    }

    let parsed_sources = if raw_sources.is_empty() {
        None
    } else {
        let mut out = Vec::with_capacity(raw_sources.len());
        for raw in raw_sources {
            let Some(p) = SourceProvider::parse_cli(raw) else {
                terminal::eprintln(&format!(
                    "错误：未知的对话来源 `{}`（支持：claude-code、codex、antigravity）。",
                    terminal::sanitize_inline(raw)
                ));
                return ExitCode::FAILURE;
            };
            out.push(p);
        }
        Some(out)
    };

    let client = human_client(paths);
    // Reload daemon config first so manual edits to config.toml are reflected before previewing.
    match client.reflect_reload().await {
        Ok(status) => match status.reload_applied {
            Some(true) => {}
            Some(false) => {
                terminal::eprintln(
                    "错误：守护进程重新加载后台整理配置超时，暂未确认生效；请稍后重试。",
                );
                return ExitCode::FAILURE;
            }
            None => {
                terminal::eprintln(
                    "错误：运行中的旧版守护进程未能确认后台整理配置已重新加载；请重启或更新守护进程后重试。",
                );
                return ExitCode::FAILURE;
            }
        },
        Err(err) => return report_reflect_route_error(&err),
    }

    let preview_req = if projects.is_empty() {
        let cwd = std::env::current_dir().ok();
        let ctx = collect(cwd.as_deref(), "silt", &|_| None);
        HumanReflectPreviewRequest {
            sources: parsed_sources,
            project_ids: None,
            cwd: ctx.cwd,
            git_remote: ctx.git_remote,
            git_common_dir: ctx.git_common_dir,
            include_backlog: include_past,
        }
    } else {
        HumanReflectPreviewRequest {
            sources: parsed_sources,
            project_ids: Some(projects.iter().cloned().map(ProjectId::from_raw).collect()),
            cwd: None,
            git_remote: None,
            git_common_dir: None,
            include_backlog: include_past,
        }
    };

    let resp = match client
        .reflect(&HumanReflectRequest {
            preview: Some(preview_req),
        })
        .await
    {
        Ok(r) => r,
        Err(err) => return report_reflect_route_error(&err),
    };
    let Some(preview) = resp.preview else {
        terminal::eprintln("错误：守护进程未返回同意预览。");
        return ExitCode::FAILURE;
    };

    if preview.resolved_projects.is_empty() {
        terminal::eprintln(
            "错误：未找到与当前目录匹配的项目；请进入已登记的项目目录，或用 `--project <项目ID>` 指定。",
        );
        return ExitCode::FAILURE;
    }

    terminal::println("即将授权后台整理对话（本次将整份替换之前的同意范围）：");
    terminal::println("  来源与目标：");
    for src in &preview.sources {
        let extra = if preview.additional_party_sources.contains(&src.provider) {
            " 【多一家会看到】"
        } else {
            ""
        };
        let short_eid = &src.engine_id[..src.engine_id.len().min(12)];
        terminal::println(&format!(
            "    - {:<12} -> {} ({}, 模型={}, id={}){}",
            src.provider.cli_name(),
            terminal::sanitize_inline(&src.destination),
            src.engine_kind.as_str(),
            terminal::sanitize_inline(&src.model),
            short_eid,
            extra
        ));
    }

    terminal::println("  放行项目：");
    for proj in &preview.resolved_projects {
        terminal::println(&format!(
            "    - {} ({})",
            proj.project_id,
            terminal::sanitize_inline(&proj.name)
        ));
    }

    terminal::println(&format!(
        "  整理范围：  {}（当前预计 {} 个会话，约 {} 字）",
        if preview.include_backlog {
            "包含过去的对话与今后新对话"
        } else {
            "仅同意之后新产生的对话"
        },
        preview.sessions,
        preview.chars
    ));

    if !preview.additional_party_projects.is_empty() {
        terminal::println("  以下项目会多一家看到：");
        for item in &preview.additional_party_projects {
            let src_names: Vec<&str> = item.sources.iter().map(|s| s.cli_name()).collect();
            terminal::println(&format!(
                "    - {} ({})：来源 {}（现有待整理 {} 个会话）",
                item.project_id,
                terminal::sanitize_inline(&item.name),
                src_names.join(", "),
                item.sessions
            ));
        }
    }

    terminal::println("  注意：所有后台整理产生的记忆都需要您亲自审批，不会自动生效。");
    terminal::println("  注意：已经发给模型的内容无法撤回。");

    match terminal::confirm_word("确认请输入 allow：", "allow") {
        Ok(true) => {}
        Ok(false) => {
            terminal::println("已取消，未保存后台整理同意。");
            return ExitCode::FAILURE;
        }
        Err(err) => {
            terminal::eprintln(&format!("错误：读取确认输入失败（{}）。", err.kind()));
            return ExitCode::FAILURE;
        }
    }

    let set_req = HumanReflectConsentSetRequest {
        sources: preview
            .sources
            .into_iter()
            .map(|s| HumanReflectConsentSetSource {
                provider: s.provider,
                engine_id: s.engine_id,
            })
            .collect(),
        project_ids: preview
            .resolved_projects
            .into_iter()
            .map(|p| p.project_id)
            .collect(),
        include_backlog: include_past,
        expected_revision: resp.status.consent_revision,
    };
    match client.reflect_consent_set(&set_req).await {
        Ok(consent) => {
            terminal::println(&format!(
                "已保存后台整理同意（revision={}，放行 {} 个来源、{} 个项目）。",
                consent.revision,
                consent.sources.len(),
                consent.allowed_projects.len()
            ));
            ExitCode::SUCCESS
        }
        Err(err) => report_reflect_route_error(&err),
    }
}

async fn run_revoke(paths: &SiltbedPaths) -> ExitCode {
    let client = human_client(paths);
    match client.reflect_consent_revoke().await {
        Ok(state) => {
            terminal::println(&format!(
                "已撤销后台整理同意（revision={}）。不再启动新整理；已经发出的内容无法撤回。",
                state.revision
            ));
            ExitCode::SUCCESS
        }
        Err(err) => report_reflect_route_error(&err),
    }
}

async fn run_trigger(paths: &SiltbedPaths) -> ExitCode {
    let client = human_client(paths);
    match client.reflect_run().await {
        Ok(resp) => {
            if resp.accepted {
                terminal::println(&format!(
                    "已触发后台整理（当前状态：{}，今日 {}/{}，等待 {}）。",
                    format_worker_state(&resp.status.state),
                    resp.status.reflected_today,
                    resp.status.daily_limit,
                    resp.status.waiting_sessions
                ));
            } else {
                terminal::println(&format!(
                    "未启动整理：{}。",
                    format_worker_state(&resp.status.state)
                ));
            }
            ExitCode::SUCCESS
        }
        Err(err) => report_reflect_route_error(&err),
    }
}

/// Format a concise single-line `reflect:` summary for `silt status` (§10.6).
pub fn format_status_line(status: &ReflectStatus) -> String {
    match &status.state {
        ReflectWorkerState::Off => "off".to_owned(),
        ReflectWorkerState::ConfigInvalid { reason } => {
            format!("config invalid ({})", terminal::sanitize_inline(reason))
        }
        ReflectWorkerState::AwaitingConsent => "awaiting consent".to_owned(),
        ReflectWorkerState::ConsentMismatch => "consent mismatch (re-allow required)".to_owned(),
        ReflectWorkerState::HumanOnly => "paused (human-only)".to_owned(),
        ReflectWorkerState::PausedPendingLimit => format!(
            "paused (pending {}/{})",
            status.pending_proposals, status.pending_limit
        ),
        ReflectWorkerState::PausedDailyLimit { .. } => format!(
            "paused (daily {}/{})",
            status.reflected_today, status.daily_limit
        ),
        ReflectWorkerState::Paused { reason, .. } => format!(
            "paused ({}: {})",
            terminal::sanitize_inline(reason),
            describe_reflect_error(reason)
        ),
        ReflectWorkerState::Running => format!(
            "running (today {}/{}, waiting {}, pending {}/{})",
            status.reflected_today,
            status.daily_limit,
            status.waiting_sessions,
            status.pending_proposals,
            status.pending_limit
        ),
        ReflectWorkerState::Idle => format!(
            "idle (today {}/{}, waiting {}, pending {}/{})",
            status.reflected_today,
            status.daily_limit,
            status.waiting_sessions,
            status.pending_proposals,
            status.pending_limit
        ),
    }
}

/// Read-only `reflect:` diagnostic line for `silt doctor` (never spawns external programs, §10.6).
pub fn print_doctor_line(paths: &SiltbedPaths) -> bool {
    let text = match read_config_text_optional(paths) {
        Ok(Some(t)) => t,
        Ok(None) => {
            terminal::println("  reflect:      off");
            return true;
        }
        Err(msg) => {
            terminal::println(&format!("  reflect:      ERROR ({msg})"));
            return false;
        }
    };

    match config::parse(&text) {
        ReflectChoice::Off => {
            terminal::println("  reflect:      off");
            true
        }
        ReflectChoice::Invalid { reason } => {
            terminal::println(&format!(
                "  reflect:      ERROR ({}: {})",
                reason,
                describe_config_reason(reason)
            ));
            false
        }
        ReflectChoice::Enabled(sel) => {
            let mut missing_bins = 0usize;
            for cfg in sel.sources().values() {
                if let ReflectEngineConfig::ClaudeCode(local) | ReflectEngineConfig::Codex(local) =
                    cfg
                    && check_program_executable(Path::new(&local.program)).is_err()
                {
                    missing_bins += 1;
                }
            }
            let consent_note = match probe_reflect_consent(paths) {
                Ok(Some(state)) => match state.active {
                    Some(c) => format!(
                        "consented (rev {}, {} projects)",
                        c.revision,
                        c.allowed_projects.len()
                    ),
                    None => "awaiting consent".to_owned(),
                },
                Ok(None) => "store absent".to_owned(),
                Err(_) => "consent unreadable".to_owned(),
            };
            let bin_note = if missing_bins > 0 {
                format!("; {missing_bins} configured program(s) missing or not executable")
            } else {
                String::new()
            };
            terminal::println(&format!(
                "  reflect:      configured ({} source(s), {consent_note}{bin_note})",
                sel.sources().len()
            ));
            missing_bins == 0
        }
    }
}

/// Optional live pause/compat note printed inside `silt doctor` when `memoryd` is running.
pub fn print_doctor_daemon_note(res: Result<&ReflectStatus, &ApiError>) {
    match res {
        Ok(st) => {
            if let ReflectWorkerState::Paused { reason, .. } = &st.state {
                terminal::println(&format!(
                    "  reflect_live: paused ({}: {})",
                    terminal::sanitize_inline(reason),
                    describe_reflect_error(reason)
                ));
            }
        }
        Err(err) if is_route_not_found(err) => {
            terminal::println(
                "  reflect_live: unsupported (running memoryd is an older version without reflect support)",
            );
        }
        Err(_) => {}
    }
}

fn read_config_text_optional(paths: &SiltbedPaths) -> Result<Option<String>, String> {
    let cfg_path = paths.config_file();
    let meta = match fs::symlink_metadata(&cfg_path) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("无法访问 config.toml（{}）", err.kind())),
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err("config.toml 必须是普通文件".to_owned());
    }
    if meta.len() > MAX_CONFIG_FILE_BYTES {
        return Err("config.toml 超过大小上限".to_owned());
    }
    fs::read_to_string(&cfg_path)
        .map(Some)
        .map_err(|err| format!("无法读取 config.toml（{}）", err.kind()))
}

fn report_reflect_route_error(err: &ApiError) -> ExitCode {
    if is_route_not_found(err) {
        terminal::eprintln(
            "错误：当前运行的 memoryd 版本较旧，不支持后台整理接口（请先运行 `silt stop` 重启守护进程）。",
        );
        return ExitCode::FAILURE;
    }
    if let ApiError::Remote { code, .. } = err {
        let desc = describe_reflect_error(code);
        if desc != "发生未知错误" {
            terminal::eprintln(&format!(
                "错误（{}）：{desc}",
                terminal::sanitize_inline(code)
            ));
            return ExitCode::FAILURE;
        }
    }
    report_api_error(err)
}
