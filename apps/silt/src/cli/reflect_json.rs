//! Structured `--json` operations and config-editing subcommands for `silt reflect`
//! (`docs/REFLECT_PLAN.md` §11.1, `docs/PHASE_3_PLAN.md` §17.1–§17.2).

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use serde::Serialize;
use siltbed_api::ApiError;
use siltbed_core::api::human::ReflectStatus;
use siltbed_core::model::SourceProvider;
use siltbed_core::paths::SiltbedPaths;
use siltbed_embed::config::ConfigError;
use siltbed_embed::secrets::{self, SecretError, SecretFileStatus};
use siltbed_human_api::HumanClient;
use siltbed_reflect::config::{
    self, ConfiguredEngine, LocalAgentConfig, OpenAiCompatibleReflectConfig, ReflectChoice,
    ReflectEngineConfig, ReflectEngineKind, UpsertReflectApiInput,
};
use siltbed_reflect::detect::{default_agent_search_dirs, detect_agent_in_dirs};
use siltbed_reflect::process::check_program_executable;

use crate::cli::config_store::{
    CONFIG_LOCK_TIMEOUT, CommitSecretError, ConfigFileError, ConfigStoreLock, DaemonReloadFailure,
    DaemonReloadOutcome, MAX_SECRET_CREATE_RETRIES, ReplacedSecretTarget, ZeroizingSecret,
    cleanup_replaced_secret_after_reload, commit_config_with_optional_secret_hooks,
    emit_json_error, is_daemon_definitely_not_running, read_config_text_strict_typed,
    read_secret_from_stdin, update_config_file_typed_with_writer, write_config_text_atomic,
    write_json_line, write_secret_mode,
};
use crate::cli::format::is_route_not_found;
use crate::cli::reflect::{describe_config_reason, describe_reflect_error, execute_sample_test};
use crate::cli::terminal;

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ReflectConfigSourcesJson {
    pub(crate) claude_code: Option<String>,
    pub(crate) codex: Option<String>,
    pub(crate) antigravity: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ReflectConfigSummaryJson {
    pub(crate) state: &'static str,
    pub(crate) reason: Option<&'static str>,
    pub(crate) sources: ReflectConfigSourcesJson,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ConfiguredLocalAgentJson {
    pub(crate) name: String,
    pub(crate) program: String,
    pub(crate) model: Option<String>,
    pub(crate) engine_id: String,
    pub(crate) executable: bool,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct LocalAgentEntryJson {
    pub(crate) kind: &'static str,
    pub(crate) detected: Option<String>,
    pub(crate) configured: Option<ConfiguredLocalAgentJson>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ReflectApiEngineJson {
    pub(crate) name: String,
    pub(crate) base_url: String,
    pub(crate) host: String,
    pub(crate) loopback: bool,
    pub(crate) model: String,
    pub(crate) json_schema: bool,
    pub(crate) key: &'static str,
    pub(crate) engine_id: String,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct InvalidReflectEngineJson {
    pub(crate) name: String,
    pub(crate) reason: &'static str,
}

#[derive(Debug, Clone)]
pub(crate) struct ReflectEnginesSnapshot {
    pub(crate) config: ReflectConfigSummaryJson,
    pub(crate) agents: Vec<LocalAgentEntryJson>,
    pub(crate) apis: Vec<ReflectApiEngineJson>,
    pub(crate) invalid_engines: Vec<InvalidReflectEngineJson>,
    pub(crate) all_engine_names: Vec<String>,
}

#[derive(Debug)]
pub(crate) struct ReflectDaemonReloadReport {
    pub(crate) outcome: DaemonReloadOutcome,
    pub(crate) status: Option<ReflectStatus>,
    pub(crate) failure: Option<DaemonReloadFailure>,
}

#[allow(clippy::struct_excessive_bools)]
pub(crate) struct AddReflectApiArgs<'a> {
    pub(crate) name: &'a str,
    pub(crate) base_url: &'a str,
    pub(crate) model: &'a str,
    pub(crate) json_schema: bool,
    pub(crate) key_stdin: bool,
    pub(crate) replace: bool,
    pub(crate) json: bool,
}

fn current_search_dirs() -> Vec<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let path_env = std::env::var_os("PATH");
    default_agent_search_dirs(home.as_deref(), path_env.as_deref())
}

fn build_configured_local_agent_json(
    kind: ReflectEngineKind,
    cfg: &LocalAgentConfig,
) -> ConfiguredLocalAgentJson {
    let wrapped = match kind {
        ReflectEngineKind::ClaudeCode => ReflectEngineConfig::ClaudeCode(cfg.clone()),
        ReflectEngineKind::Codex => ReflectEngineConfig::Codex(cfg.clone()),
        ReflectEngineKind::OpenAiCompatible => unreachable!(),
    };
    let executable = check_program_executable(Path::new(&cfg.program)).is_ok();
    ConfiguredLocalAgentJson {
        name: cfg.engine_name.clone(),
        program: cfg.program.clone(),
        model: cfg.model.clone(),
        engine_id: wrapped.engine_id(),
        executable,
    }
}

pub(crate) fn build_reflect_api_json(
    paths: &SiltbedPaths,
    cfg: &OpenAiCompatibleReflectConfig,
) -> ReflectApiEngineJson {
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
    let engine_id = ReflectEngineConfig::OpenAiCompatible(cfg.clone()).engine_id();
    ReflectApiEngineJson {
        name: cfg.engine_name.clone(),
        base_url: cfg.base_url.clone(),
        host: cfg.host.clone(),
        loopback: cfg.is_loopback_http,
        model: cfg.model.clone(),
        json_schema: cfg.json_schema,
        key,
        engine_id,
    }
}

/// Collect the complete read-only `engines --json` snapshot using explicit `search_dirs`
/// (never spawns external programs or touches the network, §11.1).
pub(crate) fn collect_engines_snapshot_with_dirs(
    paths: &SiltbedPaths,
    search_dirs: &[PathBuf],
) -> ReflectEnginesSnapshot {
    let raw_text = read_config_text_strict_typed(paths);
    let mut assignments: BTreeMap<SourceProvider, String> = BTreeMap::new();
    let mut engines: Vec<ConfiguredEngine> = Vec::new();

    let config_summary = match &raw_text {
        Ok(None) => ReflectConfigSummaryJson {
            state: "absent",
            reason: None,
            sources: ReflectConfigSourcesJson {
                claude_code: None,
                codex: None,
                antigravity: None,
            },
        },
        Ok(Some(text)) => {
            if let Some(map) = config::source_engine_names(text) {
                assignments = map;
            }
            if let Ok(list) = config::list_engines(text) {
                engines = list;
            }
            let sources = ReflectConfigSourcesJson {
                claude_code: assignments.get(&SourceProvider::ClaudeCode).cloned(),
                codex: assignments.get(&SourceProvider::Codex).cloned(),
                antigravity: assignments.get(&SourceProvider::Antigravity).cloned(),
            };
            match config::parse(text) {
                ReflectChoice::Off => ReflectConfigSummaryJson {
                    state: "off",
                    reason: None,
                    sources,
                },
                ReflectChoice::Enabled(_) => ReflectConfigSummaryJson {
                    state: "enabled",
                    reason: None,
                    sources,
                },
                ReflectChoice::Invalid { reason } => ReflectConfigSummaryJson {
                    state: "invalid",
                    reason: Some(reason),
                    sources,
                },
            }
        }
        Err(err) => ReflectConfigSummaryJson {
            state: "unreadable",
            reason: Some(err.code),
            sources: ReflectConfigSourcesJson {
                claude_code: None,
                codex: None,
                antigravity: None,
            },
        },
    };

    let agents = [ReflectEngineKind::ClaudeCode, ReflectEngineKind::Codex]
        .into_iter()
        .map(|kind| {
            let detected =
                detect_agent_in_dirs(kind, search_dirs).map(|p| p.to_string_lossy().into_owned());
            let configured = config::select_local_agent_engine(&engines, &assignments, kind)
                .map(|cfg| build_configured_local_agent_json(kind, cfg));
            LocalAgentEntryJson {
                kind: kind.as_str(),
                detected,
                configured,
            }
        })
        .collect();

    let mut apis = Vec::new();
    let mut invalid_engines = Vec::new();
    let mut all_engine_names = Vec::new();
    for entry in &engines {
        all_engine_names.push(entry.name().to_owned());
        match entry {
            ConfiguredEngine::Valid(ReflectEngineConfig::OpenAiCompatible(cfg)) => {
                apis.push(build_reflect_api_json(paths, cfg));
            }
            ConfiguredEngine::Invalid { name, reason } => {
                invalid_engines.push(InvalidReflectEngineJson {
                    name: name.clone(),
                    reason,
                });
            }
            ConfiguredEngine::Valid(
                ReflectEngineConfig::ClaudeCode(_) | ReflectEngineConfig::Codex(_),
            ) => {}
        }
    }

    ReflectEnginesSnapshot {
        config: config_summary,
        agents,
        apis,
        invalid_engines,
        all_engine_names,
    }
}

pub(crate) fn run_engines_json(paths: &SiltbedPaths) -> ExitCode {
    #[derive(Serialize)]
    struct EnginesResultLine<'a> {
        #[serde(rename = "type")]
        kind: &'static str,
        ok: bool,
        config: &'a ReflectConfigSummaryJson,
        agents: &'a [LocalAgentEntryJson],
        apis: &'a [ReflectApiEngineJson],
        invalid_engines: &'a [InvalidReflectEngineJson],
        all_engine_names: &'a [String],
    }

    let dirs = current_search_dirs();
    let snapshot = collect_engines_snapshot_with_dirs(paths, &dirs);
    let mut out = io::stdout().lock();
    if write_json_line(
        &mut out,
        &EnginesResultLine {
            kind: "result",
            ok: true,
            config: &snapshot.config,
            agents: &snapshot.agents,
            apis: &snapshot.apis,
            invalid_engines: &snapshot.invalid_engines,
            all_engine_names: &snapshot.all_engine_names,
        },
    )
    .is_err()
    {
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

/// Notify a running daemon to reload `[reflect]` config without ever spawning or replacing it
/// (§4, §11.1, §11.2, §17.1).
pub(crate) async fn reload_running_reflect_daemon(
    paths: &SiltbedPaths,
    _json: bool,
) -> ReflectDaemonReloadReport {
    match fs::symlink_metadata(paths.daemon_socket()) {
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return ReflectDaemonReloadReport {
                outcome: DaemonReloadOutcome::NotRunning,
                status: None,
                failure: None,
            };
        }
        Err(err) => {
            return ReflectDaemonReloadReport {
                outcome: DaemonReloadOutcome::Failed,
                status: None,
                failure: Some(DaemonReloadFailure::SocketCheckFailed(err.kind())),
            };
        }
    }

    // Always use `with_no_replace()` in both `--json` and text modes so an older-protocol daemon
    // surfaces distinctly as `outdated` instead of being misreported as not running (§11.2).
    let client = HumanClient::new(paths.clone()).with_no_replace();
    match client.reflect_reload().await {
        Ok(status) => {
            let (outcome, failure) = match status.reload_applied {
                Some(true) => (DaemonReloadOutcome::Reloaded, None),
                Some(false) => (
                    DaemonReloadOutcome::Failed,
                    Some(DaemonReloadFailure::TimedOut),
                ),
                None => (DaemonReloadOutcome::Outdated, None),
            };
            ReflectDaemonReloadReport {
                outcome,
                status: Some(status),
                failure,
            }
        }
        Err(err @ ApiError::DaemonUnavailable { .. }) => {
            if is_daemon_definitely_not_running(paths) {
                ReflectDaemonReloadReport {
                    outcome: DaemonReloadOutcome::NotRunning,
                    status: None,
                    failure: None,
                }
            } else {
                ReflectDaemonReloadReport {
                    outcome: DaemonReloadOutcome::Failed,
                    status: None,
                    failure: Some(DaemonReloadFailure::Rpc(err)),
                }
            }
        }
        Err(err @ ApiError::DaemonOutdated { .. }) => ReflectDaemonReloadReport {
            outcome: DaemonReloadOutcome::Outdated,
            status: None,
            failure: Some(DaemonReloadFailure::Rpc(err)),
        },
        Err(err) if is_route_not_found(&err) => ReflectDaemonReloadReport {
            outcome: DaemonReloadOutcome::Outdated,
            status: None,
            failure: Some(DaemonReloadFailure::Rpc(err)),
        },
        Err(err) => ReflectDaemonReloadReport {
            outcome: DaemonReloadOutcome::Failed,
            status: None,
            failure: Some(DaemonReloadFailure::Rpc(err)),
        },
    }
}

fn print_reload_report_text(report: &ReflectDaemonReloadReport) {
    match report.outcome {
        DaemonReloadOutcome::Reloaded => {
            if report.status.is_some() {
                terminal::println("已通知运行中的守护进程重新加载后台整理配置。");
            }
        }
        DaemonReloadOutcome::NotRunning => {
            terminal::println("守护进程当前未运行，配置将在下次启动守护进程时生效。");
        }
        DaemonReloadOutcome::Outdated => {
            terminal::eprintln(
                "提示：配置已保存，但运行中的旧版 memoryd 版本过旧，无法确认后台整理重新加载；请重启或更新守护进程后生效。",
            );
        }
        DaemonReloadOutcome::Failed => match report.failure {
            Some(DaemonReloadFailure::TimedOut) => {
                terminal::eprintln(
                    "提示：配置已保存，但等待守护进程应用后台整理配置超时，暂未能确认已生效；请稍后检查或重启守护进程。",
                );
            }
            Some(DaemonReloadFailure::SocketCheckFailed(kind)) => {
                terminal::eprintln(&format!(
                    "提示：配置已保存，但无法确认后台状态（检查守护进程套接字失败：{kind}）；请稍后检查或重启守护进程。"
                ));
            }
            Some(DaemonReloadFailure::Rpc(ref err)) => {
                terminal::eprintln(&format!(
                    "提示：配置已保存，但通知守护进程重新加载失败（{err}）；暂未能确认新配置已生效，请稍后检查或重启守护进程。"
                ));
            }
            None => {
                terminal::eprintln(
                    "提示：配置已保存，但无法确认后台状态；请稍后检查或重启守护进程。",
                );
            }
        },
    }
}

fn parse_local_agent_kind(raw: &str) -> Option<ReflectEngineKind> {
    match raw {
        "claude-code" => Some(ReflectEngineKind::ClaudeCode),
        "codex" => Some(ReflectEngineKind::Codex),
        _ => None,
    }
}

struct SetAgentSuccess {
    kind: ReflectEngineKind,
    agent: ConfiguredLocalAgentJson,
    reload: ReflectDaemonReloadReport,
}

async fn execute_set_agent_with_hooks(
    paths: &SiltbedPaths,
    kind_raw: &str,
    program: Option<&str>,
    model: Option<&str>,
    search_dirs: &[PathBuf],
    json: bool,
    write_config: impl FnOnce(&SiltbedPaths, &str) -> Result<(), ConfigFileError>,
) -> Result<SetAgentSuccess, (&'static str, String)> {
    let Some(kind) = parse_local_agent_kind(kind_raw) else {
        return Err((
            "invalid_arguments",
            "本机 Agent 类型只支持 `claude-code` 或 `codex`。".to_owned(),
        ));
    };

    if let Some(explicit_program) = program {
        if let Err(reason) = config::validate_program_str(explicit_program) {
            return Err((reason, describe_config_reason(reason).to_owned()));
        }
        if check_program_executable(Path::new(explicit_program)).is_err() {
            return Err((
                "program_missing",
                describe_reflect_error("program_missing").to_owned(),
            ));
        }
    }

    if let Some(raw_model) = model
        && let Err(reason) = config::normalize_cli_model(raw_model)
    {
        return Err((reason, describe_config_reason(reason).to_owned()));
    }

    let detected =
        detect_agent_in_dirs(kind, search_dirs).map(|p| p.to_string_lossy().into_owned());

    let mut saved_engine: Option<LocalAgentConfig> = None;
    let res = (|| {
        let lock = ConfigStoreLock::acquire(paths)?;
        update_config_file_typed_with_writer(
            paths,
            &lock,
            describe_config_reason,
            |text| {
                let upserted =
                    config::upsert_local_agent(text, kind, program, model, detected.as_deref())?;
                match upserted.engine {
                    ReflectEngineConfig::ClaudeCode(cfg) | ReflectEngineConfig::Codex(cfg) => {
                        saved_engine = Some(cfg);
                        Ok(upserted.config_text)
                    }
                    ReflectEngineConfig::OpenAiCompatible(_) => {
                        Err(ConfigError::InvalidStructure {
                            reason: "invalid_reflect_engine",
                        })
                    }
                }
            },
            write_config,
        )
    })();

    if let Err(err) = res {
        if err.after_replace {
            let _ = reload_running_reflect_daemon(paths, json).await;
        }
        return Err((err.code, err.message));
    }

    let Some(local_cfg) = saved_engine else {
        return Err((
            "invalid_reflect_engine",
            "写入本机 Agent 配置失败。".to_owned(),
        ));
    };
    let reload = reload_running_reflect_daemon(paths, json).await;
    Ok(SetAgentSuccess {
        kind,
        agent: build_configured_local_agent_json(kind, &local_cfg),
        reload,
    })
}

pub(crate) async fn run_set_agent_cmd(
    paths: &SiltbedPaths,
    kind_raw: &str,
    program: Option<&str>,
    model: Option<&str>,
    json: bool,
) -> ExitCode {
    let dirs = current_search_dirs();
    match execute_set_agent_with_hooks(
        paths,
        kind_raw,
        program,
        model,
        &dirs,
        json,
        write_config_text_atomic,
    )
    .await
    {
        Ok(ok) => {
            if json {
                #[derive(Serialize)]
                struct SetAgentOk<'a> {
                    #[serde(rename = "type")]
                    kind: &'static str,
                    ok: bool,
                    agent_kind: &'static str,
                    agent: &'a ConfiguredLocalAgentJson,
                    daemon: &'static str,
                }
                let mut out = io::stdout().lock();
                if write_json_line(
                    &mut out,
                    &SetAgentOk {
                        kind: "result",
                        ok: true,
                        agent_kind: ok.kind.as_str(),
                        agent: &ok.agent,
                        daemon: ok.reload.outcome.as_str(),
                    },
                )
                .is_err()
                {
                    return ExitCode::FAILURE;
                }
                ExitCode::SUCCESS
            } else {
                let model_label = ok.agent.model.as_deref().unwrap_or("默认模型");
                terminal::println(&format!(
                    "已保存本机 Agent 引擎 `{}`（类型 {}，程序 {}，模型 {}）。",
                    terminal::sanitize_inline(&ok.agent.name),
                    ok.kind.as_str(),
                    terminal::sanitize_inline(&ok.agent.program),
                    terminal::sanitize_inline(model_label)
                ));
                print_reload_report_text(&ok.reload);
                ExitCode::SUCCESS
            }
        }
        Err((code, message)) => {
            if json {
                emit_json_error(code)
            } else {
                terminal::eprintln(&format!("错误：{message}"));
                ExitCode::FAILURE
            }
        }
    }
}

async fn execute_add_api_with_hooks(
    paths: &SiltbedPaths,
    args: &AddReflectApiArgs<'_>,
    secret: Option<&ZeroizingSecret>,
    write_secret_fn: impl FnMut(&Path, &str, &str, bool) -> Result<(), SecretError>,
    write_config_fn: impl FnMut(&SiltbedPaths, &str) -> Result<(), ConfigFileError>,
    restore_secret_fn: impl FnMut(
        &Path,
        &str,
        Option<secrets::SecretRollback>,
    ) -> Result<(), SecretError>,
) -> Result<(ReflectApiEngineJson, ReflectDaemonReloadReport, bool), (&'static str, String)> {
    execute_add_api_with_hooks_timeout(
        paths,
        args,
        secret,
        CONFIG_LOCK_TIMEOUT,
        write_secret_fn,
        write_config_fn,
        restore_secret_fn,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn execute_add_api_with_hooks_timeout(
    paths: &SiltbedPaths,
    args: &AddReflectApiArgs<'_>,
    secret: Option<&ZeroizingSecret>,
    lock_timeout: Duration,
    mut write_secret_fn: impl FnMut(&Path, &str, &str, bool) -> Result<(), SecretError>,
    mut write_config_fn: impl FnMut(&SiltbedPaths, &str) -> Result<(), ConfigFileError>,
    mut restore_secret_fn: impl FnMut(
        &Path,
        &str,
        Option<secrets::SecretRollback>,
    ) -> Result<(), SecretError>,
) -> Result<(ReflectApiEngineJson, ReflectDaemonReloadReport, bool), (&'static str, String)> {
    // Acquire lock once around the full read-upsert-write/rollback retry loop, then drop before
    // notifying the daemon (`docs/REFLECT_PLAN.md` §11.2).
    type CommitRes = Result<
        (config::UpsertReflectApiResult, Option<ReplacedSecretTarget>),
        (&'static str, String, bool),
    >;
    let commit_res: CommitRes = (|| {
        let lock = ConfigStoreLock::acquire_with_timeout(paths, lock_timeout)
            .map_err(|err| (err.code, err.message, false))?;
        for _ in 0..MAX_SECRET_CREATE_RETRIES {
            let existing_text = read_config_text_strict_typed(paths)
                .map_err(|err| (err.code, err.message, false))?
                .unwrap_or_default();

            let candidate = config::upsert_api_engine_with_secrets_dir(
                &existing_text,
                &UpsertReflectApiInput {
                    name: args.name,
                    base_url: args.base_url,
                    model: args.model,
                    json_schema: args.json_schema,
                    replace: args.replace,
                    set_api_key: args.key_stdin,
                },
                Some(&paths.secrets_dir()),
            )
            .map_err(|err| {
                (
                    err.code(),
                    describe_config_reason(err.code()).to_owned(),
                    false,
                )
            })?;

            // Record the old secret file's identity under the lock BEFORE replacing config.toml (§11.2).
            let replaced_target = candidate
                .replaced_secret_name
                .clone()
                .map(|old_name| ReplacedSecretTarget::capture(paths, &lock, old_name));

            match commit_config_with_optional_secret_hooks(
                paths,
                &lock,
                &candidate.config_text,
                candidate.secret_name.as_deref(),
                candidate.secret_create_new,
                secret,
                &mut write_secret_fn,
                &mut write_config_fn,
                &mut restore_secret_fn,
            ) {
                Ok(()) => return Ok((candidate, replaced_target)),
                Err(CommitSecretError::RetryCreateNew) => {}
                Err(CommitSecretError::Fatal {
                    code,
                    message,
                    after_replace,
                }) => return Err((code, message, after_replace)),
            }
        }
        Err((
            "key_in_use",
            "并发写入导致未能分配可用的新密钥文件名，请重试。".to_owned(),
            false,
        ))
    })();

    let (upserted, replaced_target) = match commit_res {
        Ok(u) => u,
        Err((code, message, after_replace)) => {
            if after_replace {
                let _ = reload_running_reflect_daemon(paths, args.json).await;
            }
            return Err((code, message));
        }
    };

    let api = build_reflect_api_json(paths, &upserted.engine);
    let reload = reload_running_reflect_daemon(paths, args.json).await;
    let old_key_retained =
        cleanup_replaced_secret_after_reload(paths, replaced_target.as_ref(), reload.outcome);
    Ok((api, reload, old_key_retained))
}

pub(crate) async fn run_add_api_cmd(
    paths: &SiltbedPaths,
    args: &AddReflectApiArgs<'_>,
) -> ExitCode {
    let secret = if args.key_stdin {
        match read_secret_from_stdin() {
            Ok(s) => Some(s),
            Err((code, message)) => {
                if args.json {
                    return emit_json_error(code);
                }
                terminal::eprintln(&format!("错误：{message}"));
                return ExitCode::FAILURE;
            }
        }
    } else {
        None
    };

    match execute_add_api_with_hooks(
        paths,
        args,
        secret.as_ref(),
        write_secret_mode,
        write_config_text_atomic,
        secrets::restore_secret_from_rollback,
    )
    .await
    {
        Ok((api, reload, old_key_retained)) => {
            if args.json {
                #[derive(Serialize)]
                struct AddApiOk<'a> {
                    #[serde(rename = "type")]
                    kind: &'static str,
                    ok: bool,
                    api: &'a ReflectApiEngineJson,
                    daemon: &'static str,
                    old_key_retained: bool,
                }
                let mut out = io::stdout().lock();
                if write_json_line(
                    &mut out,
                    &AddApiOk {
                        kind: "result",
                        ok: true,
                        api: &api,
                        daemon: reload.outcome.as_str(),
                        old_key_retained,
                    },
                )
                .is_err()
                {
                    return ExitCode::FAILURE;
                }
                ExitCode::SUCCESS
            } else {
                terminal::println(&format!(
                    "已保存后台整理自定义接口 `{}`（主机 {}，模型 {}；未同意、未联网）。",
                    terminal::sanitize_inline(&api.name),
                    terminal::sanitize_inline(&api.host),
                    terminal::sanitize_inline(&api.model)
                ));
                print_reload_report_text(&reload);
                if old_key_retained {
                    terminal::eprintln(
                        "提示：未能确认后台已切换到新配置（或仍有其他配置引用），原密钥文件已保留。",
                    );
                }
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

struct AssignSuccess {
    source: SourceProvider,
    engine: Option<String>,
    engine_id: Option<String>,
    reload: ReflectDaemonReloadReport,
}

#[allow(clippy::too_many_lines)]
async fn execute_assign_with_writer(
    paths: &SiltbedPaths,
    source_raw: &str,
    target: &str,
    expect_engine_id: Option<&str>,
    json: bool,
    write_config: impl FnOnce(&SiltbedPaths, &str) -> Result<(), ConfigFileError>,
) -> Result<AssignSuccess, (&'static str, String)> {
    let Some(source) = SourceProvider::parse_cli(source_raw) else {
        return Err((
            "invalid_arguments",
            "未知的对话来源（支持：claude-code、codex、antigravity）。".to_owned(),
        ));
    };

    if target == "none" {
        if expect_engine_id.is_some() {
            return Err((
                "invalid_arguments",
                "指定 `none` 时不能携带 `--expect-engine-id`。".to_owned(),
            ));
        }
        let clear_res: Result<(), ConfigFileError> = (|| {
            let lock = ConfigStoreLock::acquire(paths)?;
            let cfg_path = paths.config_file();
            let exists = match fs::symlink_metadata(&cfg_path) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                        return Err(ConfigFileError::new(
                            "unsafe_config_path",
                            "config.toml 是符号链接或非常规文件，拒绝修改。",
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
            if exists {
                update_config_file_typed_with_writer(
                    paths,
                    &lock,
                    describe_config_reason,
                    |text| config::clear_source_engine(text, source),
                    write_config,
                )?;
            }
            Ok(())
        })();
        if let Err(err) = clear_res {
            if err.after_replace {
                let _ = reload_running_reflect_daemon(paths, json).await;
            }
            return Err((err.code, err.message));
        }
        let reload = reload_running_reflect_daemon(paths, json).await;
        return Ok(AssignSuccess {
            source,
            engine: None,
            engine_id: None,
            reload,
        });
    }

    let mut assigned_engine_id: Option<String> = None;
    let res = (|| {
        let lock = ConfigStoreLock::acquire(paths)?;
        update_config_file_typed_with_writer(
            paths,
            &lock,
            describe_config_reason,
            |text| {
                let parsed = config::parse_engine(text, target)?;
                let engine_cfg = match parsed {
                    Some(ConfiguredEngine::Valid(cfg)) => cfg,
                    Some(ConfiguredEngine::Invalid { reason, .. }) => {
                        return Err(ConfigError::InvalidStructure { reason });
                    }
                    None => {
                        return Err(ConfigError::InvalidStructure {
                            reason: "missing_reflect_engine",
                        });
                    }
                };
                let eid = engine_cfg.engine_id();
                if let Some(expected) = expect_engine_id
                    && eid != expected
                {
                    return Err(ConfigError::InvalidStructure {
                        reason: "config_changed",
                    });
                }
                let updated = config::set_source_engine(text, source, target)?;
                assigned_engine_id = Some(eid);
                Ok(updated)
            },
            write_config,
        )
    })();

    if let Err(err) = res {
        if err.after_replace {
            let _ = reload_running_reflect_daemon(paths, json).await;
        }
        return Err((err.code, err.message));
    }

    let reload = reload_running_reflect_daemon(paths, json).await;
    Ok(AssignSuccess {
        source,
        engine: Some(target.to_owned()),
        engine_id: assigned_engine_id,
        reload,
    })
}

pub(crate) async fn run_assign_cmd(
    paths: &SiltbedPaths,
    source_raw: &str,
    target: &str,
    expect_engine_id: Option<&str>,
    json: bool,
) -> ExitCode {
    match execute_assign_with_writer(
        paths,
        source_raw,
        target,
        expect_engine_id,
        json,
        write_config_text_atomic,
    )
    .await
    {
        Ok(ok) => {
            if json {
                #[derive(Serialize)]
                struct AssignOk<'a> {
                    #[serde(rename = "type")]
                    kind: &'static str,
                    ok: bool,
                    source: &'static str,
                    engine: Option<&'a str>,
                    engine_id: Option<&'a str>,
                    daemon: &'static str,
                }
                let mut out = io::stdout().lock();
                if write_json_line(
                    &mut out,
                    &AssignOk {
                        kind: "result",
                        ok: true,
                        source: ok.source.as_str(),
                        engine: ok.engine.as_deref(),
                        engine_id: ok.engine_id.as_deref(),
                        daemon: ok.reload.outcome.as_str(),
                    },
                )
                .is_err()
                {
                    return ExitCode::FAILURE;
                }
                ExitCode::SUCCESS
            } else {
                let confirmed = ok.reload.outcome == DaemonReloadOutcome::Reloaded;
                match ok.engine {
                    Some(name) if confirmed => terminal::println(&format!(
                        "已将 {} 的后台整理分配给引擎 `{}`。",
                        ok.source.cli_name(),
                        terminal::sanitize_inline(&name)
                    )),
                    Some(name) => terminal::println(&format!(
                        "已保存 {} 的后台整理引擎分配 `{}`。",
                        ok.source.cli_name(),
                        terminal::sanitize_inline(&name)
                    )),
                    None if confirmed => terminal::println(&format!(
                        "已取消 {} 的后台整理分配。",
                        ok.source.cli_name()
                    )),
                    None => terminal::println(&format!(
                        "已保存取消 {} 后台整理分配的配置。",
                        ok.source.cli_name()
                    )),
                }
                print_reload_report_text(&ok.reload);
                ExitCode::SUCCESS
            }
        }
        Err((code, message)) => {
            if json {
                emit_json_error(code)
            } else {
                terminal::eprintln(&format!("错误：{message}"));
                ExitCode::FAILURE
            }
        }
    }
}

pub(crate) async fn run_test_json(
    paths: &SiltbedPaths,
    engine_name: &str,
    expect_engine_id: Option<&str>,
) -> ExitCode {
    let text = match read_config_text_strict_typed(paths) {
        Ok(Some(t)) => t,
        Ok(None) => return emit_json_error("missing_reflect_engine"),
        Err(err) => return emit_json_error(err.code),
    };

    let cfg = match config::parse_engine(&text, engine_name) {
        Ok(Some(ConfiguredEngine::Valid(cfg))) => cfg,
        Ok(Some(ConfiguredEngine::Invalid { reason, .. })) => return emit_json_error(reason),
        Ok(None) => return emit_json_error("missing_reflect_engine"),
        Err(err) => return emit_json_error(err.code()),
    };

    let engine_id = cfg.engine_id();
    if let Some(expected) = expect_engine_id
        && engine_id != expected
    {
        return emit_json_error("config_changed");
    }

    match execute_sample_test(paths, cfg, true).await {
        Ok(outcome) => {
            #[derive(Serialize)]
            struct TestOk<'a> {
                #[serde(rename = "type")]
                kind: &'static str,
                ok: bool,
                engine: &'a str,
                engine_id: &'a str,
                elapsed_ms: u64,
                proposals: usize,
                dropped: usize,
            }
            let mut out = io::stdout().lock();
            if write_json_line(
                &mut out,
                &TestOk {
                    kind: "result",
                    ok: true,
                    engine: engine_name,
                    engine_id: &engine_id,
                    elapsed_ms: outcome.elapsed_ms,
                    proposals: outcome.proposals,
                    dropped: outcome.dropped,
                },
            )
            .is_err()
            {
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        Err(code) => emit_json_error(code),
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use crate::cli::config_store::{read_secret_from_reader, write_config_text_atomic_with_sync};

    use super::*;

    #[test]
    fn engines_snapshot_respects_injected_search_dirs_without_running_binaries() {
        let tmp = tempfile::Builder::new()
            .prefix("sbreng")
            .tempdir_in("/tmp")
            .unwrap();
        let paths = SiltbedPaths::from_root(tmp.path().join("s"));
        let bin_dir = tmp.path().join("bin");
        fs::create_dir_all(&bin_dir).unwrap();

        let fake_claude = bin_dir.join("claude");
        let sentinel = tmp.path().join("RAN");
        fs::write(
            &fake_claude,
            format!("#!/bin/sh\ntouch {}\n", sentinel.display()),
        )
        .unwrap();
        fs::set_permissions(&fake_claude, fs::Permissions::from_mode(0o700)).unwrap();

        // Empty dirs -> neither detected.
        let empty = collect_engines_snapshot_with_dirs(&paths, &[]);
        assert_eq!(empty.config.state, "absent");
        assert_eq!(empty.agents.len(), 2);
        assert_eq!(empty.agents[0].kind, "claude-code");
        assert_eq!(empty.agents[0].detected, None);
        assert_eq!(empty.agents[1].kind, "codex");
        assert_eq!(empty.agents[1].detected, None);

        // Injected bin_dir -> claude detected, codex absent, program never executed.
        let found = collect_engines_snapshot_with_dirs(&paths, std::slice::from_ref(&bin_dir));
        assert_eq!(
            found.agents[0].detected.as_deref(),
            Some(fake_claude.to_string_lossy().as_ref())
        );
        assert_eq!(found.agents[1].detected, None);
        assert!(!sentinel.exists());
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn set_agent_and_add_api_and_assign_handle_errors_and_rollback() {
        let tmp = tempfile::Builder::new()
            .prefix("sbrset")
            .tempdir_in("/tmp")
            .unwrap();
        let paths = SiltbedPaths::from_root(tmp.path().join("s"));
        let bin_dir = tmp.path().join("bin");
        fs::create_dir_all(&bin_dir).unwrap();

        // No detected program and no --program -> program_missing.
        let err = execute_set_agent_with_hooks(
            &paths,
            "claude-code",
            None,
            None,
            &[],
            true,
            write_config_text_atomic,
        )
        .await
        .err()
        .unwrap();
        assert_eq!(err.0, "program_missing");

        // Create fake executable claude -> set-agent picks it up and sets model.
        let fake_claude = bin_dir.join("claude");
        fs::write(&fake_claude, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&fake_claude, fs::Permissions::from_mode(0o700)).unwrap();

        let ok = execute_set_agent_with_hooks(
            &paths,
            "claude-code",
            None,
            Some("sonnet"),
            std::slice::from_ref(&bin_dir),
            true,
            write_config_text_atomic,
        )
        .await
        .unwrap();
        assert_eq!(ok.agent.name, "claude-code");
        assert_eq!(ok.agent.model.as_deref(), Some("sonnet"));
        assert!(ok.agent.executable);

        // `add-api` rolls back secret when config write fails before replace.
        let sec = read_secret_from_reader(&mut io::Cursor::new(b"reflect-secret-123\n".as_slice()))
            .unwrap();
        let add_args = AddReflectApiArgs {
            name: "api",
            base_url: "https://api.example.com/v1",
            model: "gpt-5",
            json_schema: true,
            key_stdin: true,
            replace: false,
            json: true,
        };
        let fail = execute_add_api_with_hooks(
            &paths,
            &add_args,
            Some(&sec),
            write_secret_mode,
            |_p, _c| Err(ConfigFileError::new("config_write_failed", "injected fail")),
            secrets::restore_secret_from_rollback,
        )
        .await
        .err()
        .unwrap();
        assert_eq!(fail.0, "config_write_failed");
        assert!(
            !paths.secrets_dir().join("api").exists(),
            "new secret must be rolled back on config write failure"
        );

        // `add-api` after-replace sync failure keeps paired files and returns `write_unconfirmed`.
        let unconf = execute_add_api_with_hooks(
            &paths,
            &add_args,
            Some(&sec),
            write_secret_mode,
            |p, content| {
                write_config_text_atomic_with_sync(p, content, |_| {
                    Err("injected sync fail".to_owned())
                })
            },
            secrets::restore_secret_from_rollback,
        )
        .await
        .err()
        .unwrap();
        assert_eq!(unconf.0, "write_unconfirmed");
        assert_eq!(
            fs::read_to_string(paths.secrets_dir().join("api")).unwrap(),
            "reflect-secret-123"
        );

        // Concurrent `AlreadyExists` race during create-new retries with next fresh name and
        // config-write failure deletes ONLY the file created by this attempt (leaving the
        // pre-existing concurrent file untouched).
        let race_args = AddReflectApiArgs {
            name: "raced",
            base_url: "https://race.example/v1",
            model: "gpt-5",
            json_schema: false,
            key_stdin: true,
            replace: false,
            json: true,
        };
        let mut injected_race = false;
        let race_err = execute_add_api_with_hooks(
            &paths,
            &race_args,
            Some(&sec),
            |dir, name, val, create_new| {
                if !injected_race && name == "raced" {
                    injected_race = true;
                    // Simulate another process creating `raced` right before our `create_new`.
                    secrets::write_secret_create_new(dir, "raced", "concurrent-winner-secret")
                        .unwrap();
                }
                write_secret_mode(dir, name, val, create_new)
            },
            |_p, _c| Err(ConfigFileError::new("config_write_failed", "injected fail")),
            secrets::restore_secret_from_rollback,
        )
        .await
        .err()
        .unwrap();
        assert_eq!(race_err.0, "config_write_failed");
        assert_eq!(
            secrets::read_secret(&paths.secrets_dir(), "raced")
                .unwrap()
                .as_str(),
            "concurrent-winner-secret",
            "concurrent winner's file must never be overwritten or deleted on rollback"
        );
        assert!(
            !paths.secrets_dir().join("raced-2").exists(),
            "only the newly created file from this attempt may be removed on rollback"
        );

        // `assign` with wrong `--expect-engine-id` returns `config_changed`.
        let assign_err = execute_assign_with_writer(
            &paths,
            "claude-code",
            "claude-code",
            Some("0".repeat(64).as_str()),
            true,
            write_config_text_atomic,
        )
        .await
        .err()
        .unwrap();
        assert_eq!(assign_err.0, "config_changed");

        // `assign` with matching engine_id succeeds.
        let assign_ok = execute_assign_with_writer(
            &paths,
            "claude-code",
            "claude-code",
            Some(&ok.agent.engine_id),
            true,
            write_config_text_atomic,
        )
        .await
        .unwrap();
        assert_eq!(assign_ok.engine.as_deref(), Some("claude-code"));

        // Holding `ConfigStoreLock` causes `add-api` to time out with `config_busy` without
        // modifying `config.toml` or `secrets/`.
        let before_cfg = fs::read_to_string(paths.config_file()).unwrap();
        let before_secrets = secrets::list_secret_entry_names(&paths.secrets_dir()).unwrap();
        let busy_secret =
            read_secret_from_reader(&mut io::Cursor::new(b"sk-busy-reflect\n".as_slice())).unwrap();
        let _held = ConfigStoreLock::acquire(&paths).unwrap();
        let busy_err = execute_add_api_with_hooks_timeout(
            &paths,
            &AddReflectApiArgs {
                name: "busy-api",
                base_url: "https://busy.example/v1",
                model: "m",
                json_schema: false,
                key_stdin: true,
                replace: false,
                json: true,
            },
            Some(&busy_secret),
            Duration::from_millis(60),
            write_secret_mode,
            write_config_text_atomic,
            secrets::restore_secret_from_rollback,
        )
        .await
        .expect_err("add-api must fail with config_busy when lock is held");
        assert_eq!(busy_err.0, "config_busy");
        assert_eq!(fs::read_to_string(paths.config_file()).unwrap(), before_cfg);
        assert_eq!(
            secrets::list_secret_entry_names(&paths.secrets_dir()).unwrap(),
            before_secrets
        );
    }
}
