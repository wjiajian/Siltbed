//! Local embedding management CLI (`silt embedding`, `docs/MODULES_AND_ACCESS.md` §4.5).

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
use siltbed_embed::config::{self, ConfiguredProfile, EmbeddingChoice, OpenAiCompatibleConfig};
use siltbed_embed::files::{self, FileState, FilesError, Progress};
use siltbed_embed::secrets::{self, SecretError};
use siltbed_embed::{Embedder, HttpEmbedder, LocalEmbedder};
use siltbed_store::probe_embedding_consent;

use crate::cli::config_store::ConfigStoreLock;
use crate::cli::embedding_json::{
    AddRemoteArgs, collect_list_snapshot, read_config_text_strict_typed, run_add_cmd,
    run_download_json, run_list_json, run_off_cmd, run_use_cmd,
};
use crate::cli::format::{format_ts, human_client, is_route_not_found, report_api_error};
use crate::cli::terminal;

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

impl EmbeddingArgs {
    /// Returns `true` when the invocation requests `--json` structured stdout with silent stderr.
    pub const fn is_json(&self) -> bool {
        matches!(
            self.command,
            EmbeddingSubcommand::List { json: true }
                | EmbeddingSubcommand::Download { json: true, .. }
                | EmbeddingSubcommand::Use { json: true, .. }
                | EmbeddingSubcommand::Off { json: true }
                | EmbeddingSubcommand::Add { json: true, .. }
        )
    }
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
    List {
        /// 以 JSON 行输出（给客户端使用，stderr 不输出任何内容）。
        #[arg(long)]
        json: bool,
    },
    /// 下载内置模型文件，或从本地目录导入并核对 SHA-256。
    Download {
        /// 内置模型名称（见 `silt embedding list`）。
        model: String,
        /// 从本地目录导入模型文件而非联网下载。
        #[arg(long)]
        from: Option<PathBuf>,
        /// 以 JSON 行输出进度与结果（stderr 不输出任何内容）。
        #[arg(long)]
        json: bool,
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
        /// 仅当目标配置的 `spec_id` 与该值一致时才切换，否则返回 `config_changed`。
        #[arg(long = "expect-spec", allow_hyphen_values = true)]
        expect_spec: Option<String>,
        /// 仅当现有外发同意的修订号与该值一致时才切换，否则返回 `config_changed`。
        #[arg(long = "expect-consent-revision", allow_hyphen_values = true)]
        expect_consent_revision: Option<i64>,
        /// 以 JSON 行输出结果（stderr 不输出任何内容）。
        #[arg(long)]
        json: bool,
    },
    /// 关闭向量补算（保留已有向量库文件，下次开启可继续使用）。
    Off {
        /// 以 JSON 行输出结果（stderr 不输出任何内容）。
        #[arg(long)]
        json: bool,
    },
    /// 添加或更新在线供应商配置（只写配置，不启用、不联网）。
    Add {
        /// 配置名称（仅允许 [A-Za-z0-9_-]{1,64}，不能与内置模型同名）。
        name: String,
        /// `OpenAI` 兼容接口地址（例如 `<https://api.example.com/v1>`）。
        #[arg(long = "base-url", allow_hyphen_values = true)]
        base_url: String,
        /// 远端模型名称。
        #[arg(long, allow_hyphen_values = true)]
        model: String,
        /// 向量维度（1–4096）。
        #[arg(long, allow_hyphen_values = true)]
        dimensions: i64,
        /// 余弦相似度门槛（0 到 1 之间）。
        #[arg(long = "min-similarity", allow_hyphen_values = true)]
        min_similarity: f64,
        /// 从标准输入读取一行 API 密钥并保存到 `<root>/secrets/`。
        #[arg(long = "key-stdin")]
        key_stdin: bool,
        /// 允许覆盖已有的非启用在线供应商配置（保留其他键与注释）。
        #[arg(long)]
        replace: bool,
        /// 以 JSON 行输出结果（stderr 不输出任何内容）。
        #[arg(long)]
        json: bool,
    },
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
        EmbeddingSubcommand::List { json: true } => run_list_json(paths),
        EmbeddingSubcommand::List { json: false } => run_list(paths),
        EmbeddingSubcommand::Download {
            model,
            from,
            json: true,
        } => run_download_json(paths, &model, from.as_deref()),
        EmbeddingSubcommand::Download {
            model,
            from,
            json: false,
        } => run_download(paths, &model, from.as_deref()),
        EmbeddingSubcommand::Test { model } => run_test(paths, model.as_deref()),
        EmbeddingSubcommand::Use {
            model,
            expect_spec,
            expect_consent_revision,
            json,
        } => {
            run_use_cmd(
                paths,
                &model,
                expect_spec.as_deref(),
                expect_consent_revision,
                json,
            )
            .await
        }
        EmbeddingSubcommand::Off { json } => run_off_cmd(paths, json).await,
        EmbeddingSubcommand::Add {
            name,
            base_url,
            model,
            dimensions,
            min_similarity,
            key_stdin,
            replace,
            json,
        } => {
            run_add_cmd(
                paths,
                &AddRemoteArgs {
                    name: &name,
                    base_url: &base_url,
                    model: &model,
                    dimensions,
                    min_similarity,
                    key_stdin,
                    replace,
                    json,
                },
            )
            .await
        }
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
    let snapshot = collect_list_snapshot(paths);

    terminal::println("内置嵌入模型：");
    for model in &snapshot.models {
        let dl = match model.state {
            "ready" => "已下载",
            "incomplete" => "未完成",
            _ => "未下载",
        };
        let in_use = if model.in_use { "使用中" } else { "-" };
        terminal::println(&format!(
            "  {:<24} {:>4} 维  {:>9}  {:<4}  {}",
            model.name,
            model.dimensions,
            format_bytes(model.total_bytes),
            dl,
            in_use
        ));
    }

    if !snapshot.remotes.is_empty() {
        terminal::println("在线向量供应商（config.toml）：");
        for cfg in &snapshot.remotes {
            let in_use = if cfg.in_use { "使用中" } else { "-" };
            terminal::println(&format!(
                "  {:<20} {:>4} 维  门槛={:<4.2}  主机={}  模型={}  {}",
                cfg.profile, cfg.dimensions, cfg.min_similarity, cfg.host, cfg.model, in_use
            ));
        }
    }

    match snapshot.config.state {
        "invalid" => {
            if let Some(reason) = snapshot.config.reason {
                terminal::eprintln(&format!(
                    "提示：当前 config.toml 里的向量配置无效（{}），视为未开启。",
                    describe_config_reason(reason)
                ));
            }
        }
        "unreadable" => {
            if let Some(msg) = snapshot.unreadable_message {
                terminal::eprintln(&format!("提示：无法读取 config.toml（{msg}）。"));
            }
        }
        _ => {}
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
            let _lock = match ConfigStoreLock::acquire(paths) {
                Ok(lock) => lock,
                Err(err) => {
                    terminal::eprintln(&format!("错误：{}", err.message));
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
            let _lock = match ConfigStoreLock::acquire(paths) {
                Ok(lock) => lock,
                Err(err) => {
                    terminal::eprintln(&format!("错误：{}", err.message));
                    return ExitCode::FAILURE;
                }
            };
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
        expected_revision: Some(preview.revision),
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

async fn run_status(paths: &SiltbedPaths) -> ExitCode {
    let client = human_client(paths);
    let status = match client.embedding().await {
        Ok(st) => st,
        Err(err) => return report_embedding_route_error(&err),
    };

    print_embedding_status_detail(&status);
    ExitCode::SUCCESS
}

pub(crate) fn report_embedding_route_error(err: &ApiError) -> ExitCode {
    if is_route_not_found(err) {
        terminal::eprintln(
            "错误：运行中的旧版 memoryd 不支持向量状态接口；请运行 `silt stop` 重启守护进程或通过 `silt setup` 更新。",
        );
        return ExitCode::FAILURE;
    }
    if let ApiError::Remote { code, .. } = err
        && code == siltbed_api::routes::error_codes::CONSENT_CHANGED
    {
        terminal::eprintln(
            "错误（consent_changed）：外发同意状态在别处发生了变化，请重新运行命令核对后再确认。",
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

pub(crate) fn format_status_summary(status: &EmbeddingStatus) -> String {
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
    read_config_text_strict_typed(paths).map_err(|err| err.message)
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

pub(crate) fn describe_config_reason(code: &str) -> &'static str {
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
        "invalid_profile_name" => "配置名称只能包含字母、数字、下划线和短横线（1–64 字符）",
        "name_reserved" => "配置名称不能与内置模型同名",
        "profile_exists" => "已存在同名配置（如需覆盖请加 --replace）",
        "profile_in_use" => "该配置正在使用中，不能直接修改",
        "profile_not_remote" => "同名配置不是在线供应商，不能修改",
        "key_required" => "接口地址的协议、主机或端口已变更，请通过 --key-stdin 重新提供密钥",
        "key_in_use" => "该密钥名称同时被其他配置引用，拒绝覆盖",
        "no_available_profile_name" => "没有可用的内置模型配置名称",
        "unsafe_config_path" => "配置文件路径不安全（符号链接或非常规文件）",
        "config_too_large" => "配置文件过大",
        "config_unreadable" => "配置文件不可读",
        "config_write_failed" => "写入配置文件失败",
        "write_unconfirmed" => "文件已替换但目录同步失败，结果未知",
        "invalid_arguments" => "命令参数格式无效",
        "invalid_utf8" => "配置文件不是有效 UTF-8",
        _ => "配置格式无效",
    }
}

pub(crate) fn format_secret_error(err: &SecretError) -> &'static str {
    match err {
        SecretError::InvalidName => "密钥名称不合法（只允许 [A-Za-z0-9_-]{1,64}）",
        SecretError::Missing => "密钥文件不存在",
        SecretError::AlreadyExists => "目标密钥文件已存在",
        SecretError::Symlink => "拒绝符号链接或非常规文件",
        SecretError::UnsafePermissions => "目录或文件权限不安全（要求目录 0700、文件 0600）",
        SecretError::InvalidContent => "密钥内容为空或包含非法控制字符",
        SecretError::TooLarge => "密钥文件过大",
        SecretError::WriteUnconfirmed { .. } => "密钥文件已替换但目录同步失败，结果未知",
        SecretError::Io { .. } => "文件系统读写失败",
    }
}

pub(crate) fn format_files_error(err: &FilesError) -> String {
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
        FilesError::Cancelled => "下载或导入已取消".to_owned(),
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
