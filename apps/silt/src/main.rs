//! Single-binary entry point (`silt`) for Siltbed.

use std::process::ExitCode;

use clap::{Parser, Subcommand};
use siltbed_api::human::HumanClient;
use siltbed_core::paths::{SILTBED_HOME_ENV, SiltbedPaths};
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
    Daemon,
    /// Run the MCP stdio server (stdout reserved exclusively for MCP JSON-RPC).
    Mcp,
    /// Read-only diagnostics for environment, bundled SQLite, stores, and daemon status.
    Doctor,
}

#[tokio::main]
async fn main() -> ExitCode {
    init_stderr_tracing();

    let cli = Cli::parse();
    let paths = match resolve_paths() {
        Ok(p) => p,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::FAILURE;
        }
    };

    match cli.command {
        Commands::Daemon => match siltbed_daemon::run_until_signal(&paths).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::FAILURE
            }
        },
        Commands::Mcp => match siltbed_mcp::serve_stdio(paths).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::FAILURE
            }
        },
        Commands::Doctor => run_doctor(&paths).await,
    }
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
        match TruthStore::open_read_only(&store_path).and_then(|s| s.integrity_check()) {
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

    if paths.daemon_socket().exists() {
        let client = HumanClient::new(paths.clone());
        match client.hello().await {
            Ok(hello) => println!(
                "  memoryd:      running (pid {}, rpc v{}, schema v{})",
                hello.pid, hello.rpc_version, hello.store_schema_version
            ),
            Err(err) => println!("  memoryd:      unreachable ({err})"),
        }
    } else {
        println!("  memoryd:      stopped");
    }

    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
