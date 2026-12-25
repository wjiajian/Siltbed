//! Read-only client-setup diagnostics section for `silt doctor`.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::Path;

use siltbed_core::paths::SiltbedPaths;

use super::autostart::{LaunchdLoadState, inspect_autostart_doctor};
use super::claude_cli::{find_in_path, is_executable_file};
use super::codex::inspect_codex_config;
use super::json_edit::{inspect_claude_settings, inspect_mcp_servers_siltbed};
use super::ledger::stable_silt_path;
use super::plan::ClientTarget;
use super::program::{PathSiltStatus, inspect_path_silt, verify_program_executable};
use super::shell::{extract_shell_program, shell_quote};

/// Print the read-only client integration section of `silt doctor`.
///
/// Returns `true` when no broken symlink, unreadable config, or non-runnable
/// configured command was detected. Uninstalled or unconfigured clients are
/// reported neutrally and do not fail `doctor`.
pub fn print_doctor_section(paths: &SiltbedPaths, home: Option<&Path>) -> bool {
    let path_var = std::env::var_os("PATH");
    let mut ok = true;

    println!("  setup:");
    if !check_symlink(paths) {
        ok = false;
    }
    if !check_installed_program(paths) {
        ok = false;
    }
    check_path_silt(paths, path_var.as_deref());

    let Some(home) = home else {
        println!("    autostart:    skipped (HOME not set)");
        println!("    clients:      skipped (HOME not set)");
        return ok;
    };

    if !check_autostart(paths, home, path_var.as_deref()) {
        ok = false;
    }

    if !check_claude(home, path_var.as_deref()) {
        ok = false;
    }
    if !check_codex(home, path_var.as_deref()) {
        ok = false;
    }
    if !check_antigravity(home, path_var.as_deref()) {
        ok = false;
    }

    ok
}

fn check_installed_program(paths: &SiltbedPaths) -> bool {
    let link = stable_silt_path(paths);
    match fs::symlink_metadata(&link) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            println!("    program:      not installed");
            true
        }
        Err(_) => true,
        Ok(_) => {
            if !is_executable_file(&link) {
                return true;
            }
            let resolved = fs::canonicalize(&link).unwrap_or(link.clone());
            match verify_program_executable(&link) {
                Ok(version_line) => {
                    println!("    program:      {version_line} ({})", resolved.display());
                    true
                }
                Err(err) => {
                    println!("    program:      ERROR ({}: {err})", resolved.display());
                    false
                }
            }
        }
    }
}

fn check_path_silt(paths: &SiltbedPaths, path_var: Option<&OsStr>) {
    match inspect_path_silt(paths, path_var, None) {
        PathSiltStatus::NotOnPath => {
            println!("    path_silt:    not found on PATH");
        }
        PathSiltStatus::MatchesInstalled { path } => {
            println!("    path_silt:    {} (matches installed)", path.display());
        }
        PathSiltStatus::Differs { found, installed } => {
            println!(
                "    path_silt:    {} (differs from {}; to link: ln -sf {} {})",
                found.display(),
                installed.display(),
                shell_quote(&installed.to_string_lossy()),
                shell_quote(&found.to_string_lossy()),
            );
        }
    }
}

fn check_autostart(paths: &SiltbedPaths, home: &Path, path_var: Option<&OsStr>) -> bool {
    let status = inspect_autostart_doctor(paths, home, path_var);
    if !status.supported {
        println!("    autostart:    {}", status.plist_status);
        return true;
    }
    let loaded_label = match status.load_state {
        LaunchdLoadState::Loaded => String::from("loaded"),
        LaunchdLoadState::NotLoaded => String::from("not loaded"),
        LaunchdLoadState::SkippedIsolatedHome => String::from("not checked (isolated HOME)"),
        LaunchdLoadState::Error(msg) => format!("unknown ({msg})"),
    };
    println!(
        "    autostart:    {}; launchd: {loaded_label}",
        status.plist_status
    );
    !status.has_error
}

fn check_symlink(paths: &SiltbedPaths) -> bool {
    let link = stable_silt_path(paths);
    match fs::symlink_metadata(&link) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            println!("    symlink:      {} (absent)", link.display());
            true
        }
        Err(err) => {
            println!(
                "    symlink:      ERROR ({}: {})",
                link.display(),
                err.kind()
            );
            false
        }
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                let target_display = fs::read_link(&link).map_or_else(
                    |_| String::from("<unreadable>"),
                    |p| p.display().to_string(),
                );
                if is_executable_file(&link) {
                    println!(
                        "    symlink:      {} -> {} (ok)",
                        link.display(),
                        target_display
                    );
                    true
                } else {
                    println!(
                        "    symlink:      ERROR {} -> {} (broken or not executable)",
                        link.display(),
                        target_display
                    );
                    false
                }
            } else if is_executable_file(&link) {
                println!(
                    "    symlink:      {} (regular executable, not a symlink)",
                    link.display()
                );
                true
            } else {
                println!(
                    "    symlink:      ERROR {} (not a symlink or executable)",
                    link.display()
                );
                false
            }
        }
    }
}

fn check_claude(home: &Path, path_var: Option<&OsStr>) -> bool {
    let dir = ClientTarget::ClaudeCode.home_dir(home);
    if !dir.is_dir() {
        println!("    claude_code:  not installed ({} absent)", dir.display());
        return true;
    }

    let mut ok = true;
    let settings_path = ClientTarget::ClaudeCode.config_path(home);
    let hook_status = match read_utf8_if_present(&settings_path) {
        ReadState::Absent => String::from("hook: not configured"),
        ReadState::Error(msg) => {
            ok = false;
            format!("hook: ERROR ({msg})")
        }
        ReadState::Text(src) => match inspect_claude_settings(&src) {
            Ok(Some(cmd)) => match extract_shell_program(&cmd) {
                Some(prog) if is_command_runnable(&prog, path_var) => {
                    String::from("hook: configured (runnable)")
                }
                _ => {
                    ok = false;
                    String::from("hook: ERROR (configured command not runnable)")
                }
            },
            Ok(None) => String::from("hook: not configured"),
            Err(msg) => {
                ok = false;
                format!("hook: ERROR ({msg})")
            }
        },
    };

    // Read-only inspection of `~/.claude.json` avoids spawning external `claude`.
    let claude_json = home.join(".claude.json");
    let mcp_status = match read_utf8_if_present(&claude_json) {
        ReadState::Absent => String::from("mcp: not configured"),
        ReadState::Error(msg) => {
            ok = false;
            format!("mcp: ERROR ({msg})")
        }
        ReadState::Text(src) => match inspect_mcp_servers_siltbed(&src) {
            Ok(Some((cmd, _))) => {
                if is_command_runnable(&cmd, path_var) {
                    String::from("mcp: configured (runnable)")
                } else {
                    ok = false;
                    String::from("mcp: ERROR (configured command not runnable)")
                }
            }
            Ok(None) => String::from("mcp: not configured"),
            Err(msg) => {
                ok = false;
                format!("mcp: ERROR ({msg})")
            }
        },
    };

    println!("    claude_code:  {hook_status}; {mcp_status}");
    ok
}

fn check_codex(home: &Path, path_var: Option<&OsStr>) -> bool {
    let dir = ClientTarget::Codex.home_dir(home);
    if !dir.is_dir() {
        println!("    codex:        not installed ({} absent)", dir.display());
        return true;
    }

    let cfg_path = ClientTarget::Codex.config_path(home);
    match read_utf8_if_present(&cfg_path) {
        ReadState::Absent => {
            println!("    codex:        not configured (config.toml absent)");
            true
        }
        ReadState::Error(msg) => {
            println!("    codex:        ERROR ({msg})");
            false
        }
        ReadState::Text(src) => match inspect_codex_config(&src) {
            Err(msg) => {
                println!("    codex:        ERROR ({msg})");
                false
            }
            Ok(info) => {
                let mut ok = true;
                let mcp_status = match info.mcp_command {
                    Some(cmd) if is_command_runnable(&cmd, path_var) => {
                        "mcp: configured (runnable)"
                    }
                    Some(_) => {
                        ok = false;
                        "mcp: ERROR (configured command not runnable)"
                    }
                    None => "mcp: not configured",
                };
                let hook_status = match info.hook_command {
                    Some(cmd) => match extract_shell_program(&cmd) {
                        Some(prog) if is_command_runnable(&prog, path_var) => {
                            "hook: configured (runnable)"
                        }
                        _ => {
                            ok = false;
                            "hook: ERROR (configured command not runnable)"
                        }
                    },
                    None => "hook: not configured",
                };
                println!("    codex:        {mcp_status}; {hook_status}");
                ok
            }
        },
    }
}

fn check_antigravity(home: &Path, path_var: Option<&OsStr>) -> bool {
    let dir = ClientTarget::Antigravity.home_dir(home);
    if !dir.is_dir() {
        println!("    antigravity:  not installed ({} absent)", dir.display());
        return true;
    }

    let cfg_path = ClientTarget::Antigravity.config_path(home);
    match read_utf8_if_present(&cfg_path) {
        ReadState::Absent => {
            println!("    antigravity:  not configured (mcp_config.json absent)");
            true
        }
        ReadState::Error(msg) => {
            println!("    antigravity:  ERROR ({msg})");
            false
        }
        ReadState::Text(src) => {
            if src
                .bytes()
                .all(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
            {
                println!("    antigravity:  mcp: not configured");
                true
            } else {
                match inspect_mcp_servers_siltbed(&src) {
                    Ok(Some((cmd, _))) => {
                        if is_command_runnable(&cmd, path_var) {
                            println!("    antigravity:  mcp: configured (runnable)");
                            true
                        } else {
                            println!(
                                "    antigravity:  mcp: ERROR (configured command not runnable)"
                            );
                            false
                        }
                    }
                    Ok(None) => {
                        println!("    antigravity:  mcp: not configured");
                        true
                    }
                    Err(msg) => {
                        println!("    antigravity:  ERROR ({msg})");
                        false
                    }
                }
            }
        }
    }
}

enum ReadState {
    Absent,
    Text(String),
    Error(String),
}

fn read_utf8_if_present(path: &Path) -> ReadState {
    match fs::symlink_metadata(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return ReadState::Absent,
        Err(err) => return ReadState::Error(format!("cannot stat ({})", err.kind())),
        Ok(meta) => {
            if meta.file_type().is_symlink() && fs::metadata(path).is_err() {
                return ReadState::Error(String::from("broken symlink"));
            }
        }
    }
    match fs::read(path) {
        Ok(bytes) => match String::from_utf8(bytes) {
            Ok(text) => ReadState::Text(text),
            Err(_) => ReadState::Error(String::from("not valid UTF-8")),
        },
        Err(err) => ReadState::Error(format!("cannot read ({})", err.kind())),
    }
}

fn is_command_runnable(program: &str, path_var: Option<&OsStr>) -> bool {
    if program.is_empty() {
        return false;
    }
    let path = Path::new(program);
    if program.contains(std::path::MAIN_SEPARATOR) || program.contains('/') {
        is_executable_file(path)
    } else {
        find_in_path(program, path_var).is_some()
    }
}
