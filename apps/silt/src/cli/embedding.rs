//! Local embedding management CLI (`silt embedding`, `docs/MODULES_AND_ACCESS.md` §4.5).

use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use clap::{Args, Subcommand};
use siltbed_api::ApiError;
use siltbed_api::scene::collect;
use siltbed_core::api::human::{
    EmbeddingQueryState, EmbeddingState, EmbeddingStatus, HumanEmbeddingConsentRequest,
    HumanEmbeddingConsentSetRequest,
};
use siltbed_core::embedding::{EmbedKind, check_and_normalize};
use siltbed_core::ids::ProjectId;
use siltbed_core::paths::SiltbedPaths;
use siltbed_embed::catalog;
use siltbed_embed::config::{
    self, ConfigError, ConfiguredProfile, EmbeddingChoice, OpenAiCompatibleConfig,
};
use siltbed_embed::files::{self, FileState, FilesError, Progress};
use siltbed_embed::secrets::{self, SecretError};
use siltbed_embed::{Embedder, HttpEmbedder, LocalEmbedder};
use siltbed_human_api::HumanClient;
use siltbed_store::probe_embedding_consent;

use crate::cli::format::{format_ts, human_client, is_route_not_found, report_api_error};
use crate::cli::terminal;
use crate::setup::ledger::{ensure_private_dir, fsync_dir, write_sibling_temp_file};

const MAX_CONFIG_FILE_BYTES: u64 = 256 * 1024;
const CONFIG_FILE_MODE: u32 = 0o600;
const TTY_PROGRESS_INTERVAL: Duration = Duration::from_millis(150);
const TEST_EMBED_DEADLINE: Duration = Duration::from_secs(120);

const SAMPLE_QUERY: &str = "How do I configure SQLite WAL mode checkpoints for durability?";
const SAMPLE_RELATED: &str =
    "Enable SQLite WAL journal mode and run periodic TRUNCATE checkpoints to keep data durable.";
const SAMPLE_UNRELATED: &str =
    "Preheat the oven to 220 degrees Celsius and bake the sourdough loaf until golden brown.";

#[derive(Debug, Args)]
pub struct EmbeddingArgs {
    #[command(subcommand)]
    pub command: EmbeddingSubcommand,
}

#[derive(Debug, Args)]
pub struct EmbeddingKeyArgs {
    #[command(subcommand)]
    pub command: EmbeddingKeySubcommand,
}

#[derive(Debug, Subcommand)]
pub enum EmbeddingKeySubcommand {
    /// 设置或更新名为 <name> 的 API 密钥（保存到 secrets/<name>，权限 0600）。
    Set {
        /// 密钥名称（仅允许 [A-Za-z0-9_-]{1,64}，与 config.toml 中的 `file:<name>` 对应）。
        name: String,
    },
    /// 删除名为 <name> 的 API 密钥文件。
    Rm {
        /// 密钥名称。
        name: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum EmbeddingSubcommand {
    /// 列出内置本地嵌入模型与配置中的在线供应商。
    List,
    /// 下载内置模型文件，或从本地目录导入并核对 SHA-256。
    Download {
        /// 内置模型名称（见 `silt embedding list`）。
        model: String,
        /// 从本地目录导入模型文件而非联网下载。
        #[arg(long)]
        from: Option<PathBuf>,
    },
    /// 不经守护进程：用内置写死样例测试本地模型或在线供应商配置。
    Test {
        /// 要测试的内置模型名或配置名（省略时使用当前配置）。
        model: Option<String>,
    },
    /// 启用指定的内置模型或配置名，并在守护进程运行时通知重新加载。
    Use {
        /// 内置模型名或 config.toml 中的配置名（见 `silt embedding list`）。
        model: String,
    },
    /// 关闭向量补算（保留已有向量库文件，下次开启可继续使用）。
    Off,
    /// 查看守护进程的向量补算状态、进度与占用空间。
    Status,
    /// 管理在线供应商使用的本地 API 密钥文件（`<root>/secrets/<name>`）。
    Key(EmbeddingKeyArgs),
    /// 明确同意向在线供应商发送指定项目的内容（需要交互终端并输入主机名确认）。
    Allow {
        /// config.toml 中的在线供应商配置名。
        profile: String,
        /// 要放行的项目 ID（可重复指定；省略时仅针对当前目录所属项目）。
        #[arg(long = "project", value_name = "PROJECT_ID")]
        projects: Vec<String>,
        /// 连同原始对话事件一起外发（默认仅外发记忆）。
        #[arg(long = "include-conversations")]
        include_conversations: bool,
    },
    /// 撤销当前的在线向量外发同意（随时可用，不需要交互终端）。
    Revoke,
}

pub async fn run_embedding(paths: &SiltbedPaths, args: EmbeddingArgs) -> ExitCode {
    match args.command {
        EmbeddingSubcommand::List => run_list(paths),
        EmbeddingSubcommand::Download { model, from } => {
            run_download(paths, &model, from.as_deref())
        }
        EmbeddingSubcommand::Test { model } => run_test(paths, model.as_deref()),
        EmbeddingSubcommand::Use { model } => run_use(paths, &model).await,
        EmbeddingSubcommand::Off => run_off(paths).await,
        EmbeddingSubcommand::Status => run_status(paths).await,
        EmbeddingSubcommand::Key(key_args) => run_key(paths, key_args),
        EmbeddingSubcommand::Allow {
            profile,
            projects,
            include_conversations,
        } => run_allow(paths, &profile, &projects, include_conversations).await,
        EmbeddingSubcommand::Revoke => run_revoke(paths).await,
    }
}

fn run_list(paths: &SiltbedPaths) -> ExitCode {
    let raw_text = read_config_text_strict(paths);
    let current = match &raw_text {
        Ok(None) => ConfigRead::Absent,
        Ok(Some(text)) => ConfigRead::Parsed(config::parse(text)),
        Err(msg) => ConfigRead::Error(msg.clone()),
    };
    let active_model = match &current {
        ConfigRead::Parsed(EmbeddingChoice::Builtin(m)) => Some(m.name),
        ConfigRead::Absent
        | ConfigRead::Parsed(
            EmbeddingChoice::Off
            | EmbeddingChoice::OpenAiCompatible(_)
            | EmbeddingChoice::Invalid { .. },
        )
        | ConfigRead::Error(_) => None,
    };
    let active_profile = match &raw_text {
        Ok(Some(text)) => config::active_profile_name(text),
        _ => None,
    };

    terminal::println("内置嵌入模型：");
    for model in catalog::all() {
        let dl = match files::state(&paths.models_dir(), model) {
            FileState::Ready => "已下载",
            FileState::Incomplete => "未完成",
            FileState::Missing => "未下载",
        };
        let in_use = if active_model == Some(model.name) {
            "使用中"
        } else {
            "-"
        };
        terminal::println(&format!(
            "  {:<24} {:>4} 维  {:>9}  {:<4}  {}",
            model.name,
            model.dimensions,
            format_bytes(model.total_bytes()),
            dl,
            in_use
        ));
    }

    if let Ok(Some(ref text)) = raw_text
        && let Ok(profiles) = config::list_profiles(text)
    {
        let remote_profiles: Vec<&OpenAiCompatibleConfig> = profiles
            .iter()
            .filter_map(|p| match p {
                ConfiguredProfile::OpenAiCompatible(cfg) => Some(cfg),
                _ => None,
            })
            .collect();
        if !remote_profiles.is_empty() {
            terminal::println("在线向量供应商（config.toml）：");
            for cfg in remote_profiles {
                let in_use = if active_profile.as_deref() == Some(cfg.profile_name.as_str()) {
                    "使用中"
                } else {
                    "-"
                };
                terminal::println(&format!(
                    "  {:<20} {:>4} 维  门槛={:<4.2}  主机={}  模型={}  {}",
                    cfg.profile_name,
                    cfg.dimensions,
                    cfg.min_similarity,
                    cfg.host,
                    cfg.model,
                    in_use
                ));
            }
        }
    }

    match current {
        ConfigRead::Parsed(EmbeddingChoice::Invalid { reason }) => {
            terminal::eprintln(&format!(
                "提示：当前 config.toml 里的向量配置无效（{}），视为未开启。",
                describe_config_reason(reason)
            ));
        }
        ConfigRead::Error(msg) => {
            terminal::eprintln(&format!("提示：无法读取 config.toml（{msg}）。"));
        }
        ConfigRead::Absent | ConfigRead::Parsed(_) => {}
    }

    ExitCode::SUCCESS
}

fn run_download(paths: &SiltbedPaths, model_name: &str, from: Option<&Path>) -> ExitCode {
    let Some(model) = catalog::find(model_name) else {
        print_unknown_model_error(model_name);
        return ExitCode::FAILURE;
    };

    let models_dir = paths.models_dir();
    let mut printer = ProgressPrinter::new();
    let res = if let Some(dir) = from {
        terminal::println(&format!(
            "正在从 {} 导入模型 {}（共 {}）...",
            dir.display(),
            model.name,
            format_bytes(model.total_bytes())
        ));
        files::import(&models_dir, model, dir, &mut |p| printer.update(p))
    } else {
        terminal::println(&format!(
            "正在下载模型 {}（共 {}）...",
            model.name,
            format_bytes(model.total_bytes())
        ));
        files::download(&models_dir, model, &mut |p| printer.update(p))
    };
    printer.finish();

    match res {
        Ok(()) => {
            terminal::println(&format!(
                "模型 {} 已就绪，SHA-256 核对通过。运行 `silt embedding use {}` 启用。",
                model.name, model.name
            ));
            ExitCode::SUCCESS
        }
        Err(err) => {
            terminal::eprintln(&format!(
                "错误：获取模型 {} 失败：{}",
                model.name,
                format_files_error(&err)
            ));
            ExitCode::FAILURE
        }
    }
}

enum TestTarget {
    Builtin(&'static catalog::BuiltinModel),
    Remote(OpenAiCompatibleConfig),
}

fn run_test(paths: &SiltbedPaths, target_name: Option<&str>) -> ExitCode {
    let target = match target_name {
        Some(name) => {
            if let Some(m) = catalog::find(name) {
                TestTarget::Builtin(m)
            } else {
                match resolve_profile_from_config(paths, name) {
                    Ok(ConfiguredProfile::Builtin { model, .. }) => TestTarget::Builtin(model),
                    Ok(ConfiguredProfile::OpenAiCompatible(cfg)) => TestTarget::Remote(cfg),
                    Ok(ConfiguredProfile::Invalid { reason, .. }) => {
                        terminal::eprintln(&format!(
                            "错误：配置 `{name}` 无效（{}）。",
                            describe_config_reason(reason)
                        ));
                        return ExitCode::FAILURE;
                    }
                    Err(msg) => {
                        terminal::eprintln(&format!("错误：{msg}"));
                        return ExitCode::FAILURE;
                    }
                }
            }
        }
        None => match inspect_config_file(paths) {
            ConfigRead::Parsed(EmbeddingChoice::Builtin(m)) => TestTarget::Builtin(m),
            ConfigRead::Parsed(EmbeddingChoice::OpenAiCompatible(cfg)) => TestTarget::Remote(cfg),
            ConfigRead::Absent | ConfigRead::Parsed(EmbeddingChoice::Off) => {
                terminal::eprintln(
                    "错误：当前未启用嵌入模型，请指定模型名或配置名，例如 `silt embedding test multilingual-e5-small`。",
                );
                return ExitCode::FAILURE;
            }
            ConfigRead::Parsed(EmbeddingChoice::Invalid { reason }) => {
                terminal::eprintln(&format!(
                    "错误：当前 config.toml 中的向量配置无效（{}），请显式指定模型名或配置名。",
                    describe_config_reason(reason)
                ));
                return ExitCode::FAILURE;
            }
            ConfigRead::Error(msg) => {
                terminal::eprintln(&format!("错误：无法读取 config.toml（{msg}）。"));
                return ExitCode::FAILURE;
            }
        },
    };

    match target {
        TestTarget::Builtin(model) => run_test_builtin(paths, model),
        TestTarget::Remote(cfg) => run_test_remote(paths, cfg),
    }
}

fn run_test_remote(paths: &SiltbedPaths, cfg: OpenAiCompatibleConfig) -> ExitCode {
    terminal::println(&format!(
        "将连接主机 {}（配置 `{}`，模型 {}），仅发送写死的样例文字，不发送任何本机记忆或对话。",
        cfg.host, cfg.profile_name, cfg.model
    ));

    let dimensions = cfg.dimensions;
    let model_name = cfg.model.clone();
    let embedder = HttpEmbedder::new(cfg, paths.secrets_dir());
    let started = Instant::now();
    let deadline = started + TEST_EMBED_DEADLINE;

    let query_vecs =
        match embedder.embed_static_samples(EmbedKind::Query, &[SAMPLE_QUERY], deadline) {
            Ok(v) => v,
            Err(err) => {
                terminal::eprintln(&format!(
                    "错误：计算查询样例向量失败（{}）：{err}",
                    err.code()
                ));
                return ExitCode::FAILURE;
            }
        };

    let doc_vecs = match embedder.embed_static_samples(
        EmbedKind::Document,
        &[SAMPLE_RELATED, SAMPLE_UNRELATED],
        deadline,
    ) {
        Ok(v) => v,
        Err(err) => {
            terminal::eprintln(&format!(
                "错误：计算文档样例向量失败（{}）：{err}",
                err.code()
            ));
            return ExitCode::FAILURE;
        }
    };

    let elapsed = started.elapsed();
    let (Some(q), Some(rel), Some(unrel)) = (query_vecs.first(), doc_vecs.first(), doc_vecs.get(1))
    else {
        terminal::eprintln("错误：向量结果数量异常。");
        return ExitCode::FAILURE;
    };
    let sim_related = dot_product(q, rel);
    let sim_unrelated = dot_product(q, unrel);

    terminal::println(&format!(
        "模型：{model_name}（{dimensions} 维），耗时 {} ms",
        elapsed.as_millis()
    ));
    terminal::println(&format!(
        "样例相似度：相关={sim_related:.4}，无关={sim_unrelated:.4}"
    ));

    if sim_related > sim_unrelated {
        terminal::println("测试通过：相关样例的向量更接近。");
        ExitCode::SUCCESS
    } else {
        terminal::eprintln("测试未通过：相关样例的相似度未高于无关样例。");
        ExitCode::FAILURE
    }
}

fn run_test_builtin(paths: &SiltbedPaths, model: &'static catalog::BuiltinModel) -> ExitCode {
    terminal::println(&format!("正在核对模型 {} 文件哈希...", model.name));
    if let Err(err) = files::verify(&paths.models_dir(), model) {
        terminal::eprintln(&format!(
            "错误：模型 {} 校验失败：{}",
            model.name,
            format_files_error(&err)
        ));
        return ExitCode::FAILURE;
    }

    let embedder = LocalEmbedder::new(&paths.models_dir(), model);
    let started = Instant::now();
    let deadline = started + TEST_EMBED_DEADLINE;

    let query_vecs = match embedder.embed(EmbedKind::Query, &[SAMPLE_QUERY], deadline) {
        Ok(raw) => match check_and_normalize(raw, 1, model.dimensions) {
            Ok(v) => v,
            Err(err) => {
                embedder.unload();
                terminal::eprintln(&format!("错误：查询向量输出不合格（{err}）。"));
                return ExitCode::FAILURE;
            }
        },
        Err(err) => {
            embedder.unload();
            terminal::eprintln(&format!("错误：计算查询向量失败（{}）：{err}", err.code()));
            return ExitCode::FAILURE;
        }
    };

    let doc_vecs = match embedder.embed(
        EmbedKind::Document,
        &[SAMPLE_RELATED, SAMPLE_UNRELATED],
        deadline,
    ) {
        Ok(raw) => match check_and_normalize(raw, 2, model.dimensions) {
            Ok(v) => v,
            Err(err) => {
                embedder.unload();
                terminal::eprintln(&format!("错误：文档向量输出不合格（{err}）。"));
                return ExitCode::FAILURE;
            }
        },
        Err(err) => {
            embedder.unload();
            terminal::eprintln(&format!("错误：计算文档向量失败（{}）：{err}", err.code()));
            return ExitCode::FAILURE;
        }
    };

    let elapsed = started.elapsed();
    embedder.unload();

    let (Some(q), Some(rel), Some(unrel)) = (query_vecs.first(), doc_vecs.first(), doc_vecs.get(1))
    else {
        terminal::eprintln("错误：向量结果数量异常。");
        return ExitCode::FAILURE;
    };
    let sim_related = dot_product(q, rel);
    let sim_unrelated = dot_product(q, unrel);

    terminal::println(&format!(
        "模型：{}（{} 维），耗时 {} ms",
        model.name,
        model.dimensions,
        elapsed.as_millis()
    ));
    terminal::println(&format!(
        "样例相似度：相关={sim_related:.4}，无关={sim_unrelated:.4}"
    ));

    if sim_related > sim_unrelated {
        terminal::println("测试通过：相关样例的向量更接近。");
        ExitCode::SUCCESS
    } else {
        terminal::eprintln("测试未通过：相关样例的相似度未高于无关样例。");
        ExitCode::FAILURE
    }
}

async fn run_use(paths: &SiltbedPaths, target_name: &str) -> ExitCode {
    if let Some(model) = catalog::find(target_name) {
        return run_use_builtin(paths, model, None).await;
    }

    match resolve_profile_from_config(paths, target_name) {
        Ok(ConfiguredProfile::Builtin { name, model }) => {
            run_use_builtin(paths, model, Some(&name)).await
        }
        Ok(ConfiguredProfile::OpenAiCompatible(cfg)) => run_use_remote(paths, cfg).await,
        Ok(ConfiguredProfile::Invalid { reason, .. }) => {
            terminal::eprintln(&format!(
                "错误：配置 `{target_name}` 无效（{}），配置未修改。",
                describe_config_reason(reason)
            ));
            ExitCode::FAILURE
        }
        Err(msg) => {
            terminal::eprintln(&format!("错误：{msg}"));
            ExitCode::FAILURE
        }
    }
}

async fn run_use_builtin(
    paths: &SiltbedPaths,
    model: &'static catalog::BuiltinModel,
    explicit_profile: Option<&str>,
) -> ExitCode {
    match files::state(&paths.models_dir(), model) {
        FileState::Ready => {}
        FileState::Missing => {
            terminal::eprintln(&format!(
                "错误：模型 {} 尚未下载，配置未修改。请先运行 `silt embedding download {}`。",
                model.name, model.name
            ));
            return ExitCode::FAILURE;
        }
        FileState::Incomplete => {
            terminal::eprintln(&format!(
                "错误：模型 {} 文件不完整，配置未修改。请先运行 `silt embedding download {}` 补全文件。",
                model.name, model.name
            ));
            return ExitCode::FAILURE;
        }
    }

    let edit_res = match explicit_profile {
        Some(profile) => update_config_file(paths, |text| config::with_profile(text, profile)),
        None => update_config_file(paths, |text| config::with_builtin(text, model)),
    };
    if let Err(msg) = edit_res {
        terminal::eprintln(&format!("错误：{msg}"));
        return ExitCode::FAILURE;
    }

    terminal::println(&format!("已将向量模型配置为 {}。", model.name));
    notify_daemon_reload_if_running(paths).await;
    ExitCode::SUCCESS
}

async fn run_use_remote(paths: &SiltbedPaths, cfg: OpenAiCompatibleConfig) -> ExitCode {
    let expected_spec_id = cfg.spec().id();
    let client = human_client(paths);
    let resp = match client
        .embedding_consent(&HumanEmbeddingConsentRequest::default())
        .await
    {
        Ok(r) => r,
        Err(err) => return report_embedding_route_error(&err),
    };

    let matched = resp
        .consent
        .as_ref()
        .is_some_and(|c| c.spec_id == expected_spec_id);
    if !matched {
        terminal::eprintln(&format!(
            "错误：尚未同意向主机 {}（配置 `{}`，模型 {}）外发内容，配置未修改。请先运行 `silt embedding allow {}`。",
            cfg.host, cfg.profile_name, cfg.model, cfg.profile_name
        ));
        return ExitCode::FAILURE;
    }

    if let Err(msg) =
        update_config_file(paths, |text| config::with_profile(text, &cfg.profile_name))
    {
        terminal::eprintln(&format!("错误：{msg}"));
        return ExitCode::FAILURE;
    }

    terminal::println(&format!(
        "已将向量配置切换为 `{}`（内容会发到 {}，模型 {}）。",
        cfg.profile_name, cfg.host, cfg.model
    ));
    notify_daemon_reload_if_running(paths).await;
    ExitCode::SUCCESS
}

fn run_key(paths: &SiltbedPaths, args: EmbeddingKeyArgs) -> ExitCode {
    match args.command {
        EmbeddingKeySubcommand::Set { name } => {
            if !secrets::validate_secret_name(&name) {
                terminal::eprintln(
                    "错误：密钥名称只能包含字母、数字、下划线和短横线（1–64 字符）。",
                );
                return ExitCode::FAILURE;
            }
            let value = match terminal::prompt_secret_line("请输入 API 密钥（不会回显）：")
            {
                Ok(Some(v)) => v,
                Ok(None) => {
                    terminal::eprintln("错误：未读取到密钥输入。");
                    return ExitCode::FAILURE;
                }
                Err(err) => {
                    terminal::eprintln(&format!("错误：读取密钥输入失败（{}）。", err.kind()));
                    return ExitCode::FAILURE;
                }
            };
            match secrets::write_secret(&paths.secrets_dir(), &name, &value) {
                Ok(()) => {
                    terminal::println(&format!(
                        "已保存密钥 `{name}`（权限 0600，可在 config.toml 中写 `api_key = \"file:{name}\"`）。"
                    ));
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    terminal::eprintln(&format!(
                        "错误：保存密钥失败：{}",
                        format_secret_error(&err)
                    ));
                    ExitCode::FAILURE
                }
            }
        }
        EmbeddingKeySubcommand::Rm { name } => {
            if !secrets::validate_secret_name(&name) {
                terminal::eprintln(
                    "错误：密钥名称只能包含字母、数字、下划线和短横线（1–64 字符）。",
                );
                return ExitCode::FAILURE;
            }
            match secrets::remove_secret(&paths.secrets_dir(), &name) {
                Ok(true) => {
                    terminal::println(&format!("已删除密钥 `{name}`。"));
                    ExitCode::SUCCESS
                }
                Ok(false) => {
                    terminal::println(&format!("密钥 `{name}` 不存在。"));
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    terminal::eprintln(&format!(
                        "错误：删除密钥失败：{}",
                        format_secret_error(&err)
                    ));
                    ExitCode::FAILURE
                }
            }
        }
    }
}

#[allow(clippy::too_many_lines)]
async fn run_allow(
    paths: &SiltbedPaths,
    profile_name: &str,
    projects: &[String],
    include_conversations: bool,
) -> ExitCode {
    if terminal::require_interactive().is_err() {
        return ExitCode::FAILURE;
    }

    let cfg = match resolve_profile_from_config(paths, profile_name) {
        Ok(ConfiguredProfile::OpenAiCompatible(cfg)) => cfg,
        Ok(ConfiguredProfile::Builtin { .. }) => {
            terminal::eprintln(&format!(
                "错误：配置 `{profile_name}` 是内置本地模型，不需要外发同意。"
            ));
            return ExitCode::FAILURE;
        }
        Ok(ConfiguredProfile::Invalid { reason, .. }) => {
            terminal::eprintln(&format!(
                "错误：配置 `{profile_name}` 无效（{}）。",
                describe_config_reason(reason)
            ));
            return ExitCode::FAILURE;
        }
        Err(msg) => {
            terminal::eprintln(&format!("错误：{msg}"));
            return ExitCode::FAILURE;
        }
    };

    let preview_req = if projects.is_empty() {
        let cwd = std::env::current_dir().ok();
        let ctx = collect(cwd.as_deref(), "silt", &|_| None);
        HumanEmbeddingConsentRequest {
            project_ids: None,
            cwd: ctx.cwd,
            git_remote: ctx.git_remote,
            git_common_dir: ctx.git_common_dir,
            include_events: include_conversations,
        }
    } else {
        HumanEmbeddingConsentRequest {
            project_ids: Some(projects.iter().cloned().map(ProjectId::from_raw).collect()),
            cwd: None,
            git_remote: None,
            git_common_dir: None,
            include_events: include_conversations,
        }
    };

    let client = human_client(paths);
    let preview = match client.embedding_consent(&preview_req).await {
        Ok(p) => p,
        Err(err) => return report_embedding_route_error(&err),
    };

    if preview.resolved_projects.is_empty() {
        terminal::eprintln(
            "错误：未找到与当前目录匹配的项目；请进入已登记的项目目录，或用 `--project <项目ID>` 指定。",
        );
        return ExitCode::FAILURE;
    }

    terminal::println("即将授权向在线向量服务外发本机内容（本次将整份替换之前的同意范围）：");
    terminal::println(&format!("  目标主机：  {}", cfg.host));
    terminal::println(&format!("  接口地址：  {}", cfg.base_url));
    terminal::println(&format!(
        "  模型：      {}（{} 维）",
        cfg.model, cfg.dimensions
    ));
    terminal::println(&format!(
        "  内容层级：  {}",
        if include_conversations {
            "记忆与对话"
        } else {
            "仅记忆（不含原始对话）"
        }
    ));
    terminal::println("  放行项目：");
    for proj in &preview.resolved_projects {
        terminal::println(&format!(
            "    - {} ({})",
            proj.project_id,
            terminal::sanitize_inline(&proj.name)
        ));
    }
    terminal::println(&format!(
        "  当前可发：  {} 条记忆（{} 字），{} 条对话（{} 字）",
        preview.stats.memories,
        preview.stats.memory_chars,
        preview.stats.events,
        preview.stats.event_chars
    ));
    if preview.stats.withheld_secret > 0 || preview.stats.withheld_unapproved > 0 {
        terminal::println(&format!(
            "  将被挡住：  未放行 {} 条，含疑似密钥 {} 条",
            preview.stats.withheld_unapproved, preview.stats.withheld_secret
        ));
    }
    terminal::println("  注意：在放行项目内发起搜索时，查询文字也会发送到该主机。");
    terminal::println("  注意：内容一旦发出将无法撤回。");

    let prompt = format!("确认请输入目标主机名 `{}`：", cfg.host);
    match terminal::confirm_word(&prompt, &cfg.host) {
        Ok(true) => {}
        Ok(false) => {
            terminal::println("已取消，未授予外发同意。");
            return ExitCode::FAILURE;
        }
        Err(err) => {
            terminal::eprintln(&format!("错误：读取确认输入失败（{}）。", err.kind()));
            return ExitCode::FAILURE;
        }
    }

    let project_ids: Vec<ProjectId> = preview
        .resolved_projects
        .into_iter()
        .map(|p| p.project_id)
        .collect();
    let set_req = HumanEmbeddingConsentSetRequest {
        spec_id: cfg.spec().id(),
        endpoint: cfg.base_url.clone(),
        model: cfg.model.clone(),
        project_ids,
        include_events: include_conversations,
    };
    match client.embedding_consent_set(&set_req).await {
        Ok(consent) => {
            terminal::println(&format!(
                "已保存外发同意（revision={}，主机 {}，放行 {} 个项目）。",
                consent.revision,
                cfg.host,
                consent.allowed_projects.len()
            ));
            ExitCode::SUCCESS
        }
        Err(err) => report_embedding_route_error(&err),
    }
}

async fn run_revoke(paths: &SiltbedPaths) -> ExitCode {
    let client = human_client(paths);
    match client.embedding_consent_revoke().await {
        Ok(state) => {
            terminal::println(&format!(
                "已撤销在线向量外发同意（revision={}）。不再发起新请求；已经发出的内容无法撤回。",
                state.revision
            ));
            ExitCode::SUCCESS
        }
        Err(err) => report_embedding_route_error(&err),
    }
}

fn resolve_profile_from_config(
    paths: &SiltbedPaths,
    profile_name: &str,
) -> Result<ConfiguredProfile, String> {
    let text = read_config_text_strict(paths)?
        .ok_or_else(|| format!("未找到内置模型或配置 `{profile_name}`（config.toml 不存在）"))?;
    let parsed = config::parse_profile(&text, profile_name).map_err(|err| {
        format!(
            "无法解析 config.toml（{}）",
            describe_config_reason(err.code())
        )
    })?;
    parsed.ok_or_else(|| format!("未找到内置模型或配置 `{profile_name}`"))
}

async fn run_off(paths: &SiltbedPaths) -> ExitCode {
    let cfg_path = paths.config_file();
    let exists = match fs::symlink_metadata(&cfg_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                terminal::eprintln(
                    "错误：config.toml 是符号链接或非常规文件，拒绝修改以保护本机文件。",
                );
                return ExitCode::FAILURE;
            }
            true
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => false,
        Err(err) => {
            terminal::eprintln(&format!("错误：无法检查 config.toml（{}）。", err.kind()));
            return ExitCode::FAILURE;
        }
    };

    if exists {
        if let Err(msg) = update_config_file(paths, config::with_off) {
            terminal::eprintln(&format!("错误：{msg}"));
            return ExitCode::FAILURE;
        }
        terminal::println(
            "已关闭向量补算（已算好的向量库文件仍保留，再次开启可继续使用；下次硬删除时会被清理）。",
        );
    } else {
        terminal::println("向量补算已处于关闭状态。");
    }

    notify_daemon_reload_if_running(paths).await;
    ExitCode::SUCCESS
}

async fn run_status(paths: &SiltbedPaths) -> ExitCode {
    let client = human_client(paths);
    let status = match client.embedding().await {
        Ok(st) => st,
        Err(err) => return report_embedding_route_error(&err),
    };

    print_embedding_status_detail(&status);
    ExitCode::SUCCESS
}

async fn notify_daemon_reload_if_running(paths: &SiltbedPaths) {
    if !paths.daemon_socket().exists() {
        terminal::println("守护进程当前未运行，配置将在下次启动守护进程时生效。");
        return;
    }

    // Never auto-spawn a daemon just to notify a config reload (§4.5).
    let client = HumanClient::new(paths.clone());
    match client.embedding_reload().await {
        Ok(status) => {
            terminal::println(&format!(
                "已通知运行中的守护进程重新加载：{}",
                format_status_summary(&status)
            ));
        }
        Err(ApiError::DaemonUnavailable { .. }) => {
            terminal::println("守护进程当前未运行，配置将在下次启动守护进程时生效。");
        }
        Err(err) if is_route_not_found(&err) => {
            terminal::eprintln(
                "提示：配置已保存，但运行中的旧版 memoryd 不支持向量重新加载接口；请运行 `silt stop` 重启守护进程或通过 `silt setup` 更新后生效。",
            );
        }
        Err(err) => {
            terminal::eprintln(&format!(
                "提示：配置已保存，但通知守护进程重新加载失败（{err}）；配置将在重启守护进程后生效。"
            ));
        }
    }
}

fn report_embedding_route_error(err: &ApiError) -> ExitCode {
    if is_route_not_found(err) {
        terminal::eprintln(
            "错误：运行中的旧版 memoryd 不支持向量状态接口；请运行 `silt stop` 重启守护进程或通过 `silt setup` 更新。",
        );
        return ExitCode::FAILURE;
    }
    report_api_error(err)
}

fn print_embedding_status_detail(status: &EmbeddingStatus) {
    terminal::println(&format!("状态：     {}", describe_state(&status.state)));
    match (&status.model, status.dimensions) {
        (Some(model), Some(dims)) => {
            terminal::println(&format!("模型：     {model}（{dims} 维）"));
        }
        (Some(model), None) => {
            terminal::println(&format!("模型：     {model}"));
        }
        (None, _) => {}
    }

    if let Some(remote) = status.remote.as_ref() {
        terminal::println(&format!("外发主机： 内容会发到 {}", remote.host));
        terminal::println(&format!(
            "外发同意： {}（放行 {} 个项目，{}）",
            if remote.consented {
                "已同意"
            } else {
                "未同意"
            },
            remote.allowed_projects,
            if remote.include_events {
                "含记忆与对话"
            } else {
                "仅记忆"
            }
        ));
        terminal::println(&format!(
            "未外发：   未放行 {}，含疑似密钥 {}",
            remote.withheld_unapproved, remote.withheld_secret
        ));
        terminal::println(&format!(
            "已发送：   {} 次请求，{} 字（自守护进程启动以来）",
            remote.requests_sent, remote.chars_sent
        ));
    }

    if !matches!(
        status.state,
        EmbeddingState::Off | EmbeddingState::ConfigInvalid { .. }
    ) {
        if let Some(qs) = status.query_state.as_ref() {
            terminal::println(&format!("查询：     {}", describe_query_state(qs)));
        }
        terminal::println(&format!(
            "已算：     {} 个实体（{} 条向量）",
            status.entities_stored, status.vectors_stored
        ));
        terminal::println(&format!(
            "待算：     {} 条记忆，{} 条事件",
            status.pending_memories, status.pending_events
        ));
        terminal::println(&format!("跳过：     {} 个实体", status.skipped_entities));
        terminal::println(&format!("占用空间： {}", format_bytes(status.file_bytes)));
    }
}

/// Format a concise one-line embedding summary for `silt status` (§4.5, §4.6, §4.7).
pub fn format_status_line(status: Option<&EmbeddingStatus>) -> String {
    match status {
        None => {
            "不支持（运行中的旧版 memoryd 不支持向量接口，请重启 `silt stop` 或更新 `silt setup`）"
                .to_owned()
        }
        Some(emb) => format_status_summary(emb),
    }
}

fn format_status_summary(status: &EmbeddingStatus) -> String {
    let mut line = match &status.state {
        EmbeddingState::Off => return "未开启".to_owned(),
        EmbeddingState::ConfigInvalid { reason } => {
            return format!("配置无效（{}）", describe_config_reason(reason));
        }
        EmbeddingState::AwaitingConsent => {
            let model = status.model.as_deref().unwrap_or("未知模型");
            format!("{model} 等待同意")
        }
        EmbeddingState::Idle | EmbeddingState::Computing | EmbeddingState::Waiting => {
            let model = status.model.as_deref().unwrap_or("未知模型");
            let pending = status
                .pending_memories
                .saturating_add(status.pending_events);
            format!(
                "{} {}（已算 {} 实体/{} 向量，待算 {}，跳过 {}，{}）",
                model,
                describe_state(&status.state),
                status.entities_stored,
                status.vectors_stored,
                pending,
                status.skipped_entities,
                format_bytes(status.file_bytes)
            )
        }
        EmbeddingState::Paused {
            reason,
            retry_at_ms,
        } => {
            let model = status.model.as_deref().unwrap_or("未知模型");
            match retry_at_ms {
                Some(ts) => format!(
                    "{model} 已暂停（原因：{reason}，下次重试 {}）",
                    format_ts(*ts)
                ),
                None => format!("{model} 已暂停（原因：{reason}）"),
            }
        }
    };
    if let Some(remote) = status.remote.as_ref() {
        line.push_str("；内容会发到 ");
        line.push_str(&remote.host);
    }
    if let Some(problem) = format_query_problem(status.query_state.as_ref()) {
        line.push('；');
        line.push_str(&problem);
    }
    line
}

/// Read-only embedding check printed as one line inside `silt doctor` (§4.5, §4.6, §4.7).
///
/// Returns `true` when embeddings are off or properly configured with ready model/key files.
pub fn print_doctor_line(paths: &SiltbedPaths) -> bool {
    match inspect_config_file(paths) {
        ConfigRead::Absent | ConfigRead::Parsed(EmbeddingChoice::Off) => {
            println!("  embedding:    未开启");
            true
        }
        ConfigRead::Parsed(EmbeddingChoice::Invalid { reason }) => {
            println!(
                "  embedding:    ERROR (config.toml 向量配置无效: {})",
                describe_config_reason(reason)
            );
            false
        }
        ConfigRead::Error(msg) => {
            println!("  embedding:    ERROR (无法读取 config.toml: {msg})");
            false
        }
        ConfigRead::Parsed(EmbeddingChoice::Builtin(model)) => {
            match files::state(&paths.models_dir(), model) {
                FileState::Ready => {
                    if model.similarity_threshold.is_none() {
                        println!(
                            "  embedding:    {} ({} 维，模型文件齐全；模型未校准，不参与搜索)",
                            model.name, model.dimensions
                        );
                    } else {
                        println!(
                            "  embedding:    {} ({} 维，模型文件齐全)",
                            model.name, model.dimensions
                        );
                    }
                    true
                }
                FileState::Missing => {
                    println!(
                        "  embedding:    ERROR ({} 模型文件缺失，请运行 `silt embedding download {}`)",
                        model.name, model.name
                    );
                    false
                }
                FileState::Incomplete => {
                    println!(
                        "  embedding:    ERROR ({} 模型文件不完整，请运行 `silt embedding download {}`)",
                        model.name, model.name
                    );
                    false
                }
            }
        }
        ConfigRead::Parsed(EmbeddingChoice::OpenAiCompatible(cfg)) => {
            let mut ok = true;
            let key_note = if let Some(ref key_name) = cfg.api_key_name {
                match secrets::check_secret_file(&paths.secrets_dir(), key_name) {
                    Ok(()) => "密钥文件就绪".to_owned(),
                    Err(err) => {
                        ok = false;
                        format!("ERROR: 密钥 `{key_name}` 不可用（{}）", err.code())
                    }
                }
            } else {
                "未配置密钥".to_owned()
            };

            let spec_id = cfg.spec().id();
            let consent_note = match probe_embedding_consent(paths) {
                Ok(Some(state)) if state.active.as_ref().is_some_and(|c| c.spec_id == spec_id) => {
                    "已同意"
                }
                Ok(_) => "等待同意",
                Err(_) => "无法读取同意状态",
            };

            println!(
                "  embedding:    {} ({} 维；内容会发到 {}；{}；{})",
                cfg.model, cfg.dimensions, cfg.host, consent_note, key_note
            );
            ok
        }
    }
}

/// Print an extra line in `silt doctor` only when the running daemon reports a semantic query
/// problem (`Uncalibrated` or `Paused`, §4.6).
pub fn print_doctor_query_warning(status: &EmbeddingStatus) {
    if let Some(problem) = format_query_problem(status.query_state.as_ref()) {
        println!("  embedding:    WARN ({problem})");
    }
}

enum ConfigRead {
    Absent,
    Parsed(EmbeddingChoice),
    Error(String),
}

fn inspect_config_file(paths: &SiltbedPaths) -> ConfigRead {
    match read_config_text_strict(paths) {
        Ok(None) => ConfigRead::Absent,
        Ok(Some(text)) => ConfigRead::Parsed(config::parse(&text)),
        Err(msg) => ConfigRead::Error(msg),
    }
}

/// Read `<root>/config.toml` strictly without creating files or following symlinks.
fn read_config_text_strict(paths: &SiltbedPaths) -> Result<Option<String>, String> {
    let path = paths.config_file();
    let meta = match fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("无法访问 config.toml（{}）", err.kind())),
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err("config.toml 必须是常规文件，不能是符号链接或目录".to_owned());
    }
    if meta.len() > MAX_CONFIG_FILE_BYTES {
        return Err("config.toml 超过大小上限".to_owned());
    }
    let bytes =
        fs::read(&path).map_err(|err| format!("读取 config.toml 失败（{}）", err.kind()))?;
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| "config.toml 不是有效的 UTF-8 文本".to_owned())
}

/// Safely read, transform, and atomically replace `<root>/config.toml` (0600, no symlinks).
fn update_config_file(
    paths: &SiltbedPaths,
    edit: impl FnOnce(&str) -> Result<String, ConfigError>,
) -> Result<(), String> {
    let existing = read_config_text_strict(paths)?.unwrap_or_default();
    let updated = edit(&existing).map_err(|err| {
        format!(
            "config.toml 无法解析（{}），原文件未被修改",
            describe_config_reason(err.code())
        )
    })?;

    ensure_private_dir(paths.root()).map_err(|err| format!("准备配置目录失败：{err}"))?;

    let cfg_path = paths.config_file();
    ensure_not_symlink_or_dir(&cfg_path)?;

    let tmp_path = write_sibling_temp_file(paths.root(), updated.as_bytes(), CONFIG_FILE_MODE)
        .map_err(|err| format!("写入临时配置文件失败：{err}"))?;

    if let Err(msg) = ensure_not_symlink_or_dir(&cfg_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(msg);
    }

    if let Err(err) = fs::rename(&tmp_path, &cfg_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("替换 config.toml 失败（{}）", err.kind()));
    }
    fsync_dir(paths.root()).map_err(|err| format!("同步配置目录失败：{err}"))?;
    Ok(())
}

fn ensure_not_symlink_or_dir(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("检查 config.toml 失败（{}）", err.kind())),
        Ok(meta) if meta.file_type().is_symlink() || !meta.file_type().is_file() => {
            Err("config.toml 是符号链接或非常规文件，拒绝覆盖".to_owned())
        }
        Ok(_) => Ok(()),
    }
}

fn describe_query_state(state: &EmbeddingQueryState) -> String {
    match state {
        EmbeddingQueryState::Ready => "可用".to_owned(),
        EmbeddingQueryState::Uncalibrated => "模型未校准（不参与搜索）".to_owned(),
        EmbeddingQueryState::Paused {
            reason,
            retry_at_ms,
        } => match retry_at_ms {
            Some(ts) => format!("已暂停（原因：{reason}，下次重试 {}）", format_ts(*ts)),
            None => format!("已暂停（原因：{reason}）"),
        },
    }
}

fn format_query_problem(state: Option<&EmbeddingQueryState>) -> Option<String> {
    match state {
        None | Some(EmbeddingQueryState::Ready) => None,
        Some(EmbeddingQueryState::Uncalibrated) => Some("查询未启用（模型未校准）".to_owned()),
        Some(EmbeddingQueryState::Paused {
            reason,
            retry_at_ms,
        }) => Some(match retry_at_ms {
            Some(ts) => format!("查询已暂停（原因：{reason}，下次重试 {}）", format_ts(*ts)),
            None => format!("查询已暂停（原因：{reason}）"),
        }),
    }
}

fn describe_state(state: &EmbeddingState) -> String {
    match state {
        EmbeddingState::Off => "未开启".to_owned(),
        EmbeddingState::ConfigInvalid { reason } => {
            format!("配置无效（{}）", describe_config_reason(reason))
        }
        EmbeddingState::AwaitingConsent => "等待同意".to_owned(),
        EmbeddingState::Idle => "空闲".to_owned(),
        EmbeddingState::Computing => "计算中".to_owned(),
        EmbeddingState::Waiting => "等待中".to_owned(),
        EmbeddingState::Paused {
            reason,
            retry_at_ms,
        } => match retry_at_ms {
            Some(ts) => format!("已暂停（原因：{reason}，下次重试 {}）", format_ts(*ts)),
            None => format!("已暂停（原因：{reason}）"),
        },
    }
}

fn describe_config_reason(code: &str) -> &'static str {
    match code {
        "invalid_toml" => "TOML 语法错误",
        "unsupported_version" => "不支持的配置版本",
        "invalid_retrieval_section" => "retrieval 段格式不正确",
        "invalid_embedding_name" => "retrieval.embedding 值不正确",
        "missing_embedding_profile" => "未找到对应的 embedding 配置项",
        "invalid_embedding_section" => "embedding 段格式不正确",
        "invalid_embedding_profile" => "embedding 配置项格式不正确",
        "missing_kind" => "缺少 kind 字段",
        "unsupported_kind" => "当前版本尚不支持该 kind",
        "missing_model" => "缺少 model 字段",
        "invalid_model" => "model 字段无效",
        "unknown_model" => "未知的内置模型名称",
        "missing_base_url" => "缺少 base_url 字段",
        "invalid_base_url" => "base_url 格式无效（禁止凭据、查询参数、片段）",
        "insecure_base_url" => "非本机回环地址必须使用 https://",
        "missing_dimensions" => "缺少 dimensions 字段",
        "invalid_dimensions" => "dimensions 必须在 1–4096 之间",
        "missing_min_similarity" => "缺少 min_similarity 门槛字段",
        "invalid_min_similarity" => "min_similarity 必须在 0 到 1 之间",
        "invalid_max_tokens" => "max_tokens 必须不小于 64",
        "invalid_query_prefix" => "query_prefix 必须是字符串",
        "invalid_document_prefix" => "document_prefix 必须是字符串",
        "secret_in_prefix" => "query_prefix 或 document_prefix 包含疑似密钥",
        "invalid_prefix_length" => "前缀长度不能接近或超过 max_tokens",
        "invalid_send_dimensions" => "send_dimensions 必须是布尔值",
        "invalid_api_key" => "api_key 只允许 `file:<名称>` 引用，禁止直接写密钥",
        "unsafe_config_path" => "配置文件路径不安全（符号链接或非常规文件）",
        "config_too_large" => "配置文件过大",
        "config_unreadable" => "配置文件不可读",
        "invalid_utf8" => "配置文件不是有效 UTF-8",
        _ => "配置格式无效",
    }
}

fn format_secret_error(err: &SecretError) -> &'static str {
    match err {
        SecretError::InvalidName => "密钥名称不合法（只允许 [A-Za-z0-9_-]{1,64}）",
        SecretError::Missing => "密钥文件不存在",
        SecretError::Symlink => "拒绝符号链接或非常规文件",
        SecretError::UnsafePermissions => "目录或文件权限不安全（要求目录 0700、文件 0600）",
        SecretError::InvalidContent => "密钥内容为空或包含非法控制字符",
        SecretError::TooLarge => "密钥文件过大",
        SecretError::Io { .. } => "文件系统读写失败",
    }
}

fn format_files_error(err: &FilesError) -> String {
    match err {
        FilesError::Missing { file } => format!("缺少必要文件 {file}"),
        FilesError::SizeMismatch {
            file,
            expected,
            actual,
        } => format!("文件 {file} 大小不符（期望 {expected} 字节，实际 {actual} 字节）"),
        FilesError::HashMismatch { file } => format!("文件 {file} 的 SHA-256 校验不通过"),
        FilesError::SizeExceeded { file, expected } => {
            format!("文件 {file} 超过预期大小（{expected} 字节）")
        }
        FilesError::UnsafePath { reason } => format!("路径不安全（{reason}）"),
        FilesError::Http {
            file,
            status: Some(code),
            reason,
        } => format!("下载 {file} 失败（HTTP {code}，{reason}）"),
        FilesError::Http {
            file,
            status: None,
            reason,
        } => format!("下载 {file} 失败（{reason}）"),
        FilesError::InsecureRedirect { file } => format!("拒绝下载 {file} 时的非 HTTPS 重定向"),
        FilesError::Busy => "另一个命令正在下载或导入这个模型".to_owned(),
        FilesError::Io { reason, source } => format!("读写失败（{reason}：{}）", source.kind()),
    }
}

fn print_unknown_model_error(name: &str) {
    let available: Vec<&str> = catalog::all().iter().map(|m| m.name).collect();
    terminal::eprintln(&format!(
        "错误：未知的内置模型 `{name}`。可选模型：{}",
        available.join("、")
    ));
}

fn dot_product(a: &[f32], b: &[f32]) -> f64 {
    a.iter()
        .zip(b.iter())
        .map(|(x, y)| f64::from(*x) * f64::from(*y))
        .sum()
}

fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    #[allow(clippy::cast_precision_loss)]
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

struct ProgressPrinter {
    is_tty: bool,
    last_file: Option<&'static str>,
    last_print: Option<Instant>,
    last_bucket: Option<u64>,
    line_open: bool,
}

impl ProgressPrinter {
    fn new() -> Self {
        Self {
            is_tty: io::stderr().is_terminal(),
            last_file: None,
            last_print: None,
            last_bucket: None,
            line_open: false,
        }
    }

    fn update(&mut self, p: Progress) {
        let file_changed = self.last_file != Some(p.file);
        let file_done = p.file_done >= p.file_total;
        let now = Instant::now();

        if self.is_tty {
            let interval_elapsed = self
                .last_print
                .is_none_or(|prev| now.duration_since(prev) >= TTY_PROGRESS_INTERVAL);
            if !file_changed && !file_done && !interval_elapsed {
                return;
            }
            let pct = percent_u64(p.total_done, p.total_bytes);
            let mut err = io::stderr().lock();
            let _ = write!(
                err,
                "\r  {:<20} {}/{}（总计 {pct}%）   ",
                p.file,
                format_bytes(p.file_done),
                format_bytes(p.file_total),
            );
            if file_done {
                let _ = writeln!(err);
                self.line_open = false;
            } else {
                self.line_open = true;
            }
            let _ = err.flush();
            self.last_file = Some(p.file);
            self.last_print = Some(now);
        } else {
            let bucket = p
                .file_done
                .saturating_mul(4)
                .checked_div(p.file_total)
                .unwrap_or(4);
            if !file_changed && !file_done && self.last_bucket == Some(bucket) {
                return;
            }
            if file_done || file_changed || bucket > 0 {
                let pct = percent_u64(p.total_done, p.total_bytes);
                terminal::eprintln(&format!(
                    "  {}: {}/{}（总计 {pct}%）",
                    p.file,
                    format_bytes(p.file_done),
                    format_bytes(p.file_total),
                ));
            }
            self.last_file = Some(p.file);
            self.last_bucket = Some(bucket);
        }
    }

    fn finish(&mut self) {
        if self.is_tty && self.line_open {
            let mut err = io::stderr().lock();
            let _ = writeln!(err);
            let _ = err.flush();
            self.line_open = false;
        }
    }
}

fn percent_u64(done: u64, total: u64) -> u64 {
    done.saturating_mul(100).checked_div(total).unwrap_or(100)
}
