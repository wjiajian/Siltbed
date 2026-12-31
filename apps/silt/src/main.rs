//! Single-binary entry point (`silt`) for Siltbed.

mod cli;
mod eval;
mod hook;
mod setup;

use std::process::ExitCode;

use clap::{Parser, Subcommand};
use siltbed_api::DAEMON_LOG_FILENAME;
use siltbed_core::api::limits::MAX_DAEMON_LOG_BYTES;
use siltbed_core::paths::{SILTBED_HOME_ENV, SiltbedPaths};
use siltbed_daemon::DaemonError;
use siltbed_human_api::HumanClient;
use siltbed_store::{TruthStore, assert_sqlite_version};
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "silt",
    version,
    about = "Siltbed — Local-first unified memory system across AI coding agents"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Run the single-writer memoryd daemon on the local UDS socket.
    Daemon {
        /// Detach into a new session (`setsid`), log to `<root>/run/memoryd.log`,
        /// and exit quietly with status 0 if another daemon already holds the lock.
        #[arg(long)]
        detached: bool,
    },
    /// Run the MCP stdio server (stdout reserved exclusively for MCP JSON-RPC).
    Mcp {
        /// Client provider name (`claude_code`, `codex`, `antigravity`, or custom).
        #[arg(long)]
        client: Option<String>,
    },
    /// Lifecycle hook handlers invoked by coding agents (always exits 0).
    Hook {
        /// Hook event and flags (handled directly so invalid arguments still exit 0 silently).
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Read-only diagnostics for environment, bundled SQLite, stores, and daemon status.
    Doctor,
    #[command(flatten)]
    Human(cli::HumanCommand),
    /// Configure Claude Code, Codex, and Antigravity to connect to Siltbed (with backups & uninstall).
    Setup(setup::SetupArgs),
    /// Check evaluation cases or run read-only retrieval benchmarks.
    Eval(eval::EvalArgs),
}

/// Cap Tokio blocking-pool teardown when `silt daemon` exits so an orphaned slow model load
/// cannot hold the process open after all stores, sockets, and locks have been closed.
const DAEMON_RUNTIME_SHUTDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(250);

fn finish_runtime(runtime: tokio::runtime::Runtime, is_daemon: bool) {
    if is_daemon {
        runtime.shutdown_timeout(DAEMON_RUNTIME_SHUTDOWN_TIMEOUT);
    }
}

fn has_structured_json_flag<I, S>(args: I) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    let mut iter = args.into_iter().skip(1);
    let Some(first) = iter.next() else {
        return false;
    };
    if first.as_ref() != "embedding" && first.as_ref() != "reflect" {
        return false;
    }
    for arg in iter {
        let s = arg.as_ref();
        if s == "--" {
            break;
        }
        if s == "--json" {
            return true;
        }
    }
    false
}

fn main() -> ExitCode {
    let started_at = std::time::Instant::now();
    if std::env::args_os().nth(1).is_some_and(|arg| arg == "hook") {
        hook::run_and_exit(started_at);
    }

    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(err) => {
            if matches!(
                err.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            ) {
                let _ = err.print();
                return ExitCode::SUCCESS;
            }
            if has_structured_json_flag(std::env::args_os()) {
                return cli::config_store::emit_json_error("invalid_arguments");
            }
            err.exit();
        }
    };
    let suppress_stderr_logs = matches!(
        cli.command,
        Commands::Human(cli::HumanCommand::Embedding(ref emb)) if emb.is_json()
    ) || matches!(
        cli.command,
        Commands::Human(cli::HumanCommand::Reflect(ref r)) if r.is_json()
    );
    let paths = match resolve_paths() {
        Ok(p) => p,
        Err(err) => {
            if suppress_stderr_logs {
                return cli::config_store::emit_json_error("config_unreadable");
            }
            eprintln!("error: {err}");
            return ExitCode::FAILURE;
        }
    };

    // Perform `setsid` and open the daemon log before spawning the tokio thread pool (§3.14).
    if matches!(cli.command, Commands::Daemon { detached: true })
        && let Err(err) = prepare_detached_process(&paths)
    {
        eprintln!("error: {err}");
        return ExitCode::FAILURE;
    }

    if !suppress_stderr_logs {
        init_stderr_tracing();
    }

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("error: failed to initialize async runtime: {err}");
            return ExitCode::FAILURE;
        }
    };

    let is_daemon = matches!(cli.command, Commands::Daemon { .. });
    let exit_code = runtime.block_on(run_command(cli.command, paths));
    finish_runtime(runtime, is_daemon);
    exit_code
}

async fn run_command(command: Commands, paths: SiltbedPaths) -> ExitCode {
    match command {
        Commands::Daemon { detached } => {
            let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
            #[cfg(debug_assertions)]
            if let Err(err) = check_debug_test_isolation(&paths, home.as_deref()) {
                eprintln!("error: {err}");
                return ExitCode::FAILURE;
            }
            // The default message may quote the text being handled, and stderr is a log file.
            std::panic::set_hook(Box::new(|info| {
                if let Some(at) = info.location() {
                    eprintln!("panicked at {}:{}", at.file(), at.line());
                }
            }));
            let config = siltbed_daemon::DaemonConfig::from_home(paths, home);
            match siltbed_daemon::run_until_signal_with_config(config).await {
                Ok(()) => ExitCode::SUCCESS,
                Err(DaemonError::AlreadyRunning { .. }) if detached => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("error: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        Commands::Mcp { client } => {
            let mut config = siltbed_mcp::McpServerConfig::new(paths);
            config.client = client;
            config.daemon_executable = std::env::current_exe().ok();
            match siltbed_mcp::serve_stdio_with_config(config).await {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("error: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        Commands::Hook { .. } => ExitCode::SUCCESS,
        Commands::Doctor => run_doctor(&paths).await,
        Commands::Human(cmd) => cli::run(cmd, paths).await,
        Commands::Setup(args) => setup::run_setup(&args, &paths).await,
        Commands::Eval(args) => eval::run(args, paths).await,
    }
}

#[cfg(unix)]
fn prepare_detached_process(paths: &SiltbedPaths) -> Result<(), std::io::Error> {
    use std::fs::{self, OpenOptions};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};

    // Become session leader so the daemon survives parent exit / terminal hangup (§3.14).
    // SAFETY: `setsid` takes no pointers and cannot violate memory safety.
    #[allow(unsafe_code)]
    unsafe {
        let _ = libc::setsid();
    }

    for dir in [paths.root(), &paths.run_dir()] {
        if !dir.exists() {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)?;
        }
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }

    let log_path = paths.run_dir().join(DAEMON_LOG_FILENAME);
    let truncate = match fs::symlink_metadata(&log_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "daemon log path must be a regular file",
                ));
            }
            meta.len() > MAX_DAEMON_LOG_BYTES
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(err) => return Err(err),
    };

    let mut opts = OpenOptions::new();
    opts.create(true).write(true).mode(0o600);
    if truncate {
        opts.truncate(true);
    } else {
        opts.append(true);
    }
    let log_file = opts.open(&log_path)?;
    fs::set_permissions(&log_path, fs::Permissions::from_mode(0o600))?;

    // Point stderr to `<root>/run/memoryd.log` so tracing and startup errors are captured even
    // when invoked directly as `silt daemon --detached`.
    // SAFETY: `log_file` holds a valid open file descriptor and `STDERR_FILENO` is fd 2.
    #[allow(unsafe_code)]
    let dup_rc = unsafe { libc::dup2(log_file.as_raw_fd(), libc::STDERR_FILENO) };
    if dup_rc < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(unix))]
fn prepare_detached_process(_paths: &SiltbedPaths) -> Result<(), std::io::Error> {
    Ok(())
}

fn init_stderr_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}

fn resolve_paths() -> Result<SiltbedPaths, siltbed_core::paths::PathError> {
    let custom = std::env::var(SILTBED_HOME_ENV).ok();
    let home = std::env::var("HOME").ok();
    SiltbedPaths::resolve_from_env(custom.as_deref(), home.as_deref())
}

async fn run_doctor(paths: &SiltbedPaths) -> ExitCode {
    let mut ok = true;

    println!("siltbed doctor (read-only)");
    println!("  version:      {}", env!("CARGO_PKG_VERSION"));
    println!("  home:         {}", paths.root().display());
    println!(
        "  home_exists:  {}",
        if paths.root().exists() {
            "yes"
        } else {
            "no (not created)"
        }
    );

    match paths.validated_daemon_socket() {
        Ok(sock) => println!("  uds_socket:   {} (length ok)", sock.display()),
        Err(err) => {
            println!("  uds_socket:   ERROR ({err})");
            ok = false;
        }
    }

    match assert_sqlite_version() {
        Ok(ver) => println!("  sqlite:       {ver} (>= 3.51.3 ok)"),
        Err(err) => {
            println!("  sqlite:       ERROR ({err})");
            ok = false;
        }
    }

    let store_path = paths.store_db();
    if store_path.exists() {
        match TruthStore::open_read_only(&store_path) {
            Ok(store) => {
                match store.integrity_check() {
                    Ok(true) => println!("  store.db:     ok (integrity_check passed)"),
                    Ok(false) => {
                        println!("  store.db:     CORRUPT (integrity_check failed)");
                        ok = false;
                    }
                    Err(err) => {
                        println!("  store.db:     ERROR ({err})");
                        ok = false;
                    }
                }
                match store.access_policy() {
                    Ok(policy) => println!(
                        "  access:       agent_mode={} require_terminal={}",
                        policy.agent_mode.cli_str(),
                        if policy.require_terminal { "on" } else { "off" }
                    ),
                    Err(err) => {
                        println!(
                            "  access:       ERROR ({err}; daemon fails closed to human-only)"
                        );
                        ok = false;
                    }
                }
            }
            Err(err) => {
                println!("  store.db:     ERROR ({err})");
                ok = false;
            }
        }
    } else {
        println!("  store.db:     absent");
    }

    println!(
        "  index.db:     {}",
        if paths.index_db().exists() {
            "present"
        } else {
            "absent"
        }
    );

    if !cli::embedding::print_doctor_line(paths) {
        ok = false;
    }
    if !cli::reflect::print_doctor_line(paths) {
        ok = false;
    }

    check_doctor_daemon(paths).await;

    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    if !setup::print_doctor_section(paths, home.as_deref()) {
        ok = false;
    }

    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

async fn check_doctor_daemon(paths: &SiltbedPaths) {
    if !paths.daemon_socket().exists() {
        println!("  memoryd:      stopped");
        return;
    }
    let client = HumanClient::new(paths.clone());
    match client.hello().await {
        Ok(hello) => {
            println!(
                "  memoryd:      running (pid {}, rpc v{}, schema v{})",
                hello.pid, hello.rpc_version, hello.store_schema_version
            );
            if let Ok(emb) = client.embedding().await {
                cli::embedding::print_doctor_query_warning(&emb);
            }
            let reflect_res = client
                .reflect(&siltbed_core::api::human::HumanReflectRequest::default())
                .await;
            cli::reflect::print_doctor_daemon_note(reflect_res.as_ref().map(|r| &r.status));
        }
        Err(err) => println!("  memoryd:      unreachable ({err})"),
    }
}

/// Prevent debug-build tests that override `SILTBED_HOME` but forget to override `HOME`
/// from scanning the developer's real transcripts (§3.16).
#[cfg(debug_assertions)]
fn check_debug_test_isolation(
    paths: &SiltbedPaths,
    env_home: Option<&std::path::Path>,
) -> Result<(), String> {
    let Some(real_home) = real_home_dir() else {
        return Ok(());
    };
    check_debug_test_isolation_against(paths.root(), env_home, &real_home)
}

#[cfg(debug_assertions)]
fn check_debug_test_isolation_against(
    data_root: &std::path::Path,
    env_home: Option<&std::path::Path>,
    real_home: &std::path::Path,
) -> Result<(), String> {
    let Some(env_home) = env_home else {
        return Ok(());
    };
    if !same_path_identity(env_home, real_home) {
        return Ok(());
    }
    if is_default_data_root(data_root, real_home) {
        return Ok(());
    }
    Err(
        "refusing to start debug daemon with a non-default data directory while HOME matches \
         the real user home directory (set HOME to an isolated temporary directory in tests)"
            .to_string(),
    )
}

#[cfg(unix)]
fn path_dev_ino(path: &std::path::Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;

    // Follow symlinks so symlink aliases resolve to the underlying directory's identity.
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.dev(), meta.ino()))
}

pub(crate) fn same_path_identity(a: &std::path::Path, b: &std::path::Path) -> bool {
    #[cfg(unix)]
    match (path_dev_ino(a), path_dev_ino(b)) {
        (Some(id_a), Some(id_b)) => return id_a == id_b,
        (Some(_), None) | (None, Some(_)) => return false,
        (None, None) => {}
    }
    lexical_normalize(a) == lexical_normalize(b)
}

#[cfg(debug_assertions)]
fn is_default_data_root(data_root: &std::path::Path, real_home: &std::path::Path) -> bool {
    let default_root = real_home.join(".siltbed");
    #[cfg(unix)]
    match (path_dev_ino(data_root), path_dev_ino(&default_root)) {
        (Some(id_a), Some(id_b)) => return id_a == id_b,
        (Some(_), None) | (None, Some(_)) => return false,
        (None, None) => {}
    }
    let norm_root = lexical_normalize(data_root);
    if norm_root == lexical_normalize(&default_root) {
        return true;
    }
    // When `~/.siltbed` does not exist yet (e.g. first run via a symlinked HOME alias),
    // accept `<parent>/.siltbed` if `<parent>` resolves to the same directory as `real_home`.
    if norm_root.file_name() == Some(std::ffi::OsStr::new(".siltbed"))
        && let Some(parent) = norm_root.parent()
    {
        return same_path_identity(parent, real_home);
    }
    false
}

fn lexical_normalize(path: &std::path::Path) -> std::path::PathBuf {
    use std::path::{Component, PathBuf};

    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[cfg(unix)]
pub(crate) fn real_home_dir() -> Option<std::path::PathBuf> {
    use std::ffi::{CStr, OsStr};
    use std::os::unix::ffi::OsStrExt;
    use std::path::PathBuf;

    const MAX_BUF_LEN: usize = 1 << 20;

    // SAFETY: `getuid` takes no pointers and always succeeds.
    #[allow(unsafe_code)]
    let uid = unsafe { libc::getuid() };

    // SAFETY: `sysconf` with `_SC_GETPW_R_SIZE_MAX` has no preconditions.
    #[allow(unsafe_code)]
    let init_len = unsafe { libc::sysconf(libc::_SC_GETPW_R_SIZE_MAX) };
    let mut buf_len = usize::try_from(init_len)
        .ok()
        .filter(|&n| n > 0)
        .unwrap_or(16_384);

    loop {
        let mut buf = vec![0u8; buf_len];
        let mut pwd = std::mem::MaybeUninit::<libc::passwd>::zeroed();
        let mut result: *mut libc::passwd = std::ptr::null_mut();

        // SAFETY: `pwd`, `buf`, and `result` are valid writable pointers for the duration of
        // `getpwuid_r`, and `buf_len` matches `buf.len()`.
        #[allow(unsafe_code)]
        let rc = unsafe {
            libc::getpwuid_r(
                uid,
                pwd.as_mut_ptr(),
                buf.as_mut_ptr().cast::<libc::c_char>(),
                buf.len(),
                &raw mut result,
            )
        };

        if rc == libc::ERANGE {
            buf_len = buf_len.saturating_mul(2);
            if buf_len > MAX_BUF_LEN {
                return None;
            }
            continue;
        }
        if rc != 0 || result.is_null() {
            return None;
        }

        // SAFETY: `getpwuid_r` returned 0 with a non-null `result`, initializing `pwd` with
        // strings pointing into `buf` which is still alive.
        #[allow(unsafe_code)]
        let pw_dir = unsafe { pwd.assume_init().pw_dir };
        if pw_dir.is_null() {
            return None;
        }
        // SAFETY: `pw_dir` is a valid NUL-terminated C string inside `buf`.
        #[allow(unsafe_code)]
        let bytes = unsafe { CStr::from_ptr(pw_dir) }.to_bytes();
        if bytes.is_empty() {
            return None;
        }
        return Some(PathBuf::from(OsStr::from_bytes(bytes)));
    }
}

#[cfg(not(unix))]
pub(crate) fn real_home_dir() -> Option<std::path::PathBuf> {
    None
}

#[cfg(all(test, debug_assertions))]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn debug_isolation_rejects_custom_root_with_real_home() {
        let real = Path::new("/Users/synthetic");
        assert!(
            check_debug_test_isolation_against(Path::new("/tmp/sb-test/s"), Some(real), real)
                .is_err()
        );
        // Trailing slash and `.` variants of real home still trigger rejection.
        assert!(
            check_debug_test_isolation_against(
                Path::new("/tmp/sb-test/s"),
                Some(Path::new("/Users/synthetic/./")),
                real,
            )
            .is_err()
        );
    }

    #[test]
    fn debug_isolation_allows_default_root_or_isolated_home() {
        let real = Path::new("/Users/synthetic");
        assert!(
            check_debug_test_isolation_against(
                Path::new("/Users/synthetic/.siltbed"),
                Some(real),
                real,
            )
            .is_ok()
        );
        assert!(
            check_debug_test_isolation_against(
                Path::new("/tmp/sb-test/s"),
                Some(Path::new("/tmp/sb-test/u")),
                real,
            )
            .is_ok()
        );
        assert!(
            check_debug_test_isolation_against(Path::new("/tmp/sb-test/s"), None, real).is_ok()
        );
    }

    #[cfg(unix)]
    #[test]
    fn debug_isolation_detects_symlink_alias_and_allows_default_root() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().expect("create temp dir");
        let real_home = tmp.path().join("real-home");
        let isolated_home = tmp.path().join("isolated-home");
        let custom_root = tmp.path().join("custom-root");
        let home_alias = tmp.path().join("home-alias");

        std::fs::create_dir_all(&real_home).unwrap();
        std::fs::create_dir_all(&isolated_home).unwrap();
        symlink(&real_home, &home_alias).unwrap();

        // Symlink alias to real home with a custom data root (absent or existing) must be rejected.
        assert!(
            check_debug_test_isolation_against(&custom_root, Some(&home_alias), &real_home)
                .is_err()
        );
        std::fs::create_dir_all(&custom_root).unwrap();
        assert!(
            check_debug_test_isolation_against(&custom_root, Some(&home_alias), &real_home)
                .is_err()
        );

        // Default `~/.siltbed` must be allowed even before the directory exists, both directly
        // and through the symlinked home alias.
        let default_root = real_home.join(".siltbed");
        let alias_default_root = home_alias.join(".siltbed");
        assert!(
            check_debug_test_isolation_against(&default_root, Some(&real_home), &real_home).is_ok()
        );
        assert!(
            check_debug_test_isolation_against(&alias_default_root, Some(&home_alias), &real_home)
                .is_ok()
        );
        assert!(
            check_debug_test_isolation_against(&alias_default_root, Some(&real_home), &real_home)
                .is_ok()
        );

        // Once `~/.siltbed` exists, direct, home-alias, and symlink-to-default paths are allowed,
        // while custom roots (even named `.siltbed` elsewhere) remain rejected.
        std::fs::create_dir_all(&default_root).unwrap();
        let root_alias = tmp.path().join("siltbed-alias");
        symlink(&default_root, &root_alias).unwrap();
        let decoy_siltbed = tmp.path().join(".siltbed");
        assert!(
            check_debug_test_isolation_against(&default_root, Some(&real_home), &real_home).is_ok()
        );
        assert!(
            check_debug_test_isolation_against(&alias_default_root, Some(&home_alias), &real_home)
                .is_ok()
        );
        assert!(
            check_debug_test_isolation_against(&root_alias, Some(&home_alias), &real_home).is_ok()
        );
        assert!(
            check_debug_test_isolation_against(&decoy_siltbed, Some(&home_alias), &real_home)
                .is_err()
        );
        assert!(
            check_debug_test_isolation_against(&custom_root, Some(&home_alias), &real_home)
                .is_err()
        );

        // Distinct isolated home with custom root is allowed.
        assert!(
            check_debug_test_isolation_against(&custom_root, Some(&isolated_home), &real_home)
                .is_ok()
        );
    }
}

#[cfg(test)]
mod runtime_tests {
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use super::*;

    #[test]
    fn daemon_runtime_shutdown_caps_wait_for_stuck_blocking_task() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("build runtime");

        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        runtime.spawn_blocking(move || {
            let _ = entered_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
        });
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("blocking task started");

        let started = Instant::now();
        finish_runtime(runtime, true);
        let elapsed = started.elapsed();

        let _ = release_tx.send(());
        assert!(
            elapsed < Duration::from_secs(2),
            "daemon runtime teardown waited {elapsed:?} for stuck blocking task"
        );
    }
}
