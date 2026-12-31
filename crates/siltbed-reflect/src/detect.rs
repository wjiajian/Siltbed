//! Read-only detection of installed local CLI agents (`claude`, `codex`) without executing
//! them or invoking a shell (`docs/REFLECT_PLAN.md` §11.1).

use std::collections::HashSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use siltbed_core::reflect::ReflectEngineKind;

use crate::process::check_program_executable;

const SYSTEM_SEARCH_DIRS: &[&str] = &["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"];

const HOME_RELATIVE_SEARCH_DIRS: &[&str] = &[
    ".local/bin",
    ".claude/local",
    ".npm-global/bin",
    ".volta/bin",
    ".asdf/shims",
];

/// Executable file name looked up for a local agent kind.
pub const fn agent_binary_name(kind: ReflectEngineKind) -> Option<&'static str> {
    match kind {
        ReflectEngineKind::ClaudeCode => Some("claude"),
        ReflectEngineKind::Codex => Some("codex"),
        ReflectEngineKind::OpenAiCompatible => None,
    }
}

/// Build the ordered, deduplicated list of absolute directories searched when locating local
/// CLI agents (`PATH` entries first, then fixed user/system install directories).
pub fn default_agent_search_dirs(home: Option<&Path>, path_env: Option<&OsStr>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut seen = HashSet::new();

    if let Some(raw_path) = path_env {
        for entry in std::env::split_paths(raw_path) {
            if entry.is_absolute() && seen.insert(entry.clone()) {
                dirs.push(entry);
            }
        }
    }

    if let Some(home_dir) = home.filter(|p| p.is_absolute()) {
        for rel in HOME_RELATIVE_SEARCH_DIRS {
            let candidate = home_dir.join(rel);
            if seen.insert(candidate.clone()) {
                dirs.push(candidate);
            }
        }
    }

    for sys in SYSTEM_SEARCH_DIRS {
        let candidate = PathBuf::from(sys);
        if seen.insert(candidate.clone()) {
            dirs.push(candidate);
        }
    }

    dirs
}

/// Locate a local agent executable strictly within `search_dirs` by checking file metadata and
/// execute permission bits only (never spawns the program and never uses a shell).
pub fn detect_agent_in_dirs(kind: ReflectEngineKind, search_dirs: &[PathBuf]) -> Option<PathBuf> {
    let bin = agent_binary_name(kind)?;
    for dir in search_dirs {
        if !dir.is_absolute() {
            continue;
        }
        let candidate = dir.join(bin);
        if check_program_executable(&candidate).is_ok() {
            return Some(candidate);
        }
    }
    None
}

/// Locate a local agent executable using the current process's `HOME` and `PATH` plus fixed
/// install directories. Never executes the binary.
pub fn detect_agent(kind: ReflectEngineKind) -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let path_env = std::env::var_os("PATH");
    let dirs = default_agent_search_dirs(home.as_deref(), path_env.as_deref());
    detect_agent_in_dirs(kind, &dirs)
}

#[cfg(test)]
mod tests {
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn detect_agent_in_dirs_checks_executability_and_order_without_running() {
        let tmp = tempfile::Builder::new()
            .prefix("sbdet")
            .tempdir_in("/tmp")
            .unwrap();
        let dir_non_exec = tmp.path().join("d1");
        let dir_subdir = tmp.path().join("d2");
        let dir_exec = tmp.path().join("d3");
        let dir_fallback = tmp.path().join("d4");
        fs::create_dir_all(&dir_non_exec).unwrap();
        fs::create_dir_all(dir_subdir.join("claude")).unwrap();
        fs::create_dir_all(&dir_exec).unwrap();
        fs::create_dir_all(&dir_fallback).unwrap();

        // Non-executable file is skipped.
        let non_exec = dir_non_exec.join("claude");
        fs::write(&non_exec, "#!/bin/sh\nexit 99\n").unwrap();
        #[cfg(unix)]
        fs::set_permissions(&non_exec, fs::Permissions::from_mode(0o600)).unwrap();

        // First executable file in search order wins (and is never executed).
        let exec_claude = dir_exec.join("claude");
        fs::write(&exec_claude, "#!/bin/sh\ntouch SHOULD_NEVER_RUN\n").unwrap();
        #[cfg(unix)]
        fs::set_permissions(&exec_claude, fs::Permissions::from_mode(0o700)).unwrap();

        let fallback_claude = dir_fallback.join("claude");
        fs::write(&fallback_claude, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        fs::set_permissions(&fallback_claude, fs::Permissions::from_mode(0o700)).unwrap();

        let dirs = vec![
            PathBuf::from("relative/ignored"),
            dir_non_exec,
            dir_subdir,
            dir_exec,
            dir_fallback,
        ];
        let found = detect_agent_in_dirs(ReflectEngineKind::ClaudeCode, &dirs);
        assert_eq!(found.as_deref(), Some(exec_claude.as_path()));
        assert!(!tmp.path().join("SHOULD_NEVER_RUN").exists());

        // Codex is absent in these directories.
        assert_eq!(detect_agent_in_dirs(ReflectEngineKind::Codex, &dirs), None);
        assert_eq!(
            detect_agent_in_dirs(ReflectEngineKind::OpenAiCompatible, &dirs),
            None
        );
    }

    #[test]
    fn default_search_dirs_deduplicates_and_ignores_relative_entries() {
        let home = PathBuf::from("/tmp/fake-home-for-unit-test");
        let path_val = std::env::join_paths([
            PathBuf::from("relative/bin"),
            PathBuf::from("/tmp/custom-bin"),
            PathBuf::from("/opt/homebrew/bin"),
            PathBuf::from("/tmp/custom-bin"),
        ])
        .unwrap();
        let dirs = default_agent_search_dirs(Some(&home), Some(path_val.as_os_str()));
        assert!(dirs.iter().all(|d| d.is_absolute()));
        assert_eq!(dirs[0], PathBuf::from("/tmp/custom-bin"));
        assert_eq!(
            dirs.iter()
                .filter(|d| d.as_path() == Path::new("/opt/homebrew/bin"))
                .count(),
            1
        );
        assert!(dirs.contains(&home.join(".local/bin")));
    }
}
