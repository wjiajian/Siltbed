//! Local process and workspace scene collection shared by `silt mcp` and `silt hook` (§3.15).
//!
//! Reads `.git`, `commondir`, `config`, and `HEAD` directly from disk (capped at 64 KiB per file)
//! without spawning `git`, so macOS never triggers Xcode Command Line Tools prompts and untrusted
//! repository configs cannot execute commands.

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use siltbed_core::api::agent::AgentContext;
use siltbed_core::ingest::{normalize_alias_path, parse_git_remote, resolve_git_common_dir};
use siltbed_core::model::is_valid_git_branch;
use siltbed_core::redact::redact;

/// Maximum bytes read from any single Git metadata file (`.git`, `commondir`, `config`, `HEAD`).
pub const MAX_GIT_FILE_BYTES: usize = 64 * 1024;

/// Maximum number of candidate child repositories reported for `ambiguous_project` (§3.15).
pub const MAX_CHILD_REPO_CANDIDATES: usize = 20;

const CLAUDE_CODE_CLIENT: &str = "claude_code";
const CODEX_CLIENT: &str = "codex";
const ANTIGRAVITY_CLIENT: &str = "antigravity";
const DEFAULT_MCP_CLIENT: &str = "mcp_client";

struct GitDirs {
    git_dir: PathBuf,
    common_dir: PathBuf,
}

/// Collect workspace and process context (`cwd`, Git metadata, and session environment variables)
/// for Agent RPC requests (§3.15).
///
/// Any unreadable, corrupt, or oversized Git file simply omits the corresponding field.
pub fn collect(
    cwd: Option<&Path>,
    client: &str,
    env: &dyn Fn(&str) -> Option<String>,
) -> AgentContext {
    let t3_thread_id = env("T3CODE_THREAD_ID").filter(|v| !v.is_empty());
    let native_session_id = if client == CLAUDE_CODE_CLIENT {
        env("CLAUDE_CODE_SESSION_ID").filter(|v| !v.is_empty())
    } else {
        None
    };

    let real_cwd = cwd.and_then(resolve_real_dir);
    let cwd_str = real_cwd.as_deref().and_then(normalize_cwd_path);
    let git = real_cwd.as_deref().and_then(discover_git_dirs);

    let (git_common_dir, git_remote, git_branch) = match git {
        Some(dirs) => {
            let common_str = dirs
                .common_dir
                .to_str()
                .and_then(|s| resolve_git_common_dir(s, None));
            let remote = parse_origin_remote(&dirs.common_dir);
            let branch = parse_head_branch(&dirs.git_dir);
            (common_str, remote, branch)
        }
        None => (None, None, None),
    };

    AgentContext {
        provider: client.to_string(),
        native_session_id,
        t3_thread_id,
        cwd: cwd_str,
        git_remote,
        git_common_dir,
        git_branch,
    }
}

/// Convenience wrapper around [`collect`] reading environment variables from the current process.
pub fn collect_from_process(cwd: Option<&Path>, client: &str) -> AgentContext {
    collect(cwd, client, &|key| std::env::var(key).ok())
}

/// Infer a canonical Siltbed client provider name from an MCP `clientInfo.name` string (§3.15).
pub fn infer_client_name(raw: Option<&str>) -> &'static str {
    let Some(name) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return DEFAULT_MCP_CLIENT;
    };
    let lower = name.to_ascii_lowercase();
    if lower.contains("claude") {
        CLAUDE_CODE_CLIENT
    } else if lower.contains("codex") {
        CODEX_CLIENT
    } else if lower.contains("antigravity") || lower == "agy" {
        ANTIGRAVITY_CLIENT
    } else {
        DEFAULT_MCP_CLIENT
    }
}

/// Returns `true` when `dir` is located inside a valid Git repository or worktree.
pub fn is_inside_git_repo(dir: &Path) -> bool {
    resolve_real_dir(dir)
        .and_then(|real| discover_git_dirs(&real))
        .is_some()
}

/// When `dir` is **not** inside a Git repository, return up to `limit` direct subdirectories
/// that are themselves Git repositories, sorted deterministically by path (§3.15).
///
/// Never scans `/` or the current `$HOME` directory (to avoid macOS TCC prompts on `Desktop` /
/// `Documents` and nonsensical root scans). Returns an empty list if `dir` is already inside a
/// repository or cannot be resolved/read.
pub fn list_child_git_repos(dir: &Path, limit: usize) -> Vec<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    list_child_git_repos_with_home(dir, home.as_deref(), limit)
}

/// Like [`list_child_git_repos`], with an explicit `home` directory override so callers and tests
/// can avoid reading the process `HOME` environment variable.
pub fn list_child_git_repos_with_home(
    dir: &Path,
    home: Option<&Path>,
    limit: usize,
) -> Vec<PathBuf> {
    if limit == 0 {
        return Vec::new();
    }
    if dir == Path::new("/") || home.is_some_and(|h| dir == h) {
        return Vec::new();
    }
    let Some(real_dir) = resolve_real_dir(dir) else {
        return Vec::new();
    };
    if is_unscannable_parent(&real_dir, home) {
        return Vec::new();
    }
    if discover_git_dirs(&real_dir).is_some() {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(&real_dir) else {
        return Vec::new();
    };

    let mut repos = Vec::new();
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let child = if file_type.is_dir() {
            entry.path()
        } else if file_type.is_symlink() {
            let Some(target) = resolve_real_dir(&entry.path()) else {
                continue;
            };
            target
        } else {
            continue;
        };
        if inspect_repo_root(&child).is_some() {
            repos.push(child);
        }
    }
    repos.sort();
    repos.dedup();
    repos.truncate(limit);
    repos
}

fn is_unscannable_parent(real_dir: &Path, home: Option<&Path>) -> bool {
    if real_dir == Path::new("/") || real_dir.parent().is_none() {
        return true;
    }
    let Some(home) = home else {
        return false;
    };
    if real_dir == home {
        return true;
    }
    resolve_real_dir(home).as_deref() == Some(real_dir)
}

/// Resolve `path` to its canonical directory on disk so symlinks pointing into another repository
/// cannot be misattributed to the parent of the link. Returns `None` when the path does not
/// exist, is not a directory, or is not searchable.
fn resolve_real_dir(path: &Path) -> Option<PathBuf> {
    let canonical = fs::canonicalize(path).ok()?;
    let meta = fs::metadata(canonical.join(".")).ok()?;
    meta.is_dir().then_some(canonical)
}

fn normalize_cwd_path(path: &Path) -> Option<String> {
    let raw = path.to_str()?;
    if raw.is_empty() {
        return None;
    }
    if path.is_absolute() {
        normalize_alias_path(raw).or_else(|| resolve_git_common_dir(raw, None))
    } else {
        Some(raw.to_string())
    }
}

fn discover_git_dirs(start: &Path) -> Option<GitDirs> {
    for ancestor in start.ancestors() {
        match inspect_dot_git(ancestor) {
            DotGitProbe::Found(dirs) => return Some(dirs),
            DotGitProbe::Absent => {}
            DotGitProbe::Stop => return None,
        }
    }
    None
}

fn inspect_repo_root(dir: &Path) -> Option<GitDirs> {
    match inspect_dot_git(dir) {
        DotGitProbe::Found(dirs) => Some(dirs),
        DotGitProbe::Absent | DotGitProbe::Stop => None,
    }
}

enum DotGitProbe {
    Found(GitDirs),
    Absent,
    /// Stop climbing upward (corrupt `.git` entry or permission error).
    Stop,
}

fn inspect_dot_git(dir: &Path) -> DotGitProbe {
    let dot_git = dir.join(".git");
    let meta = match fs::metadata(&dot_git) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return DotGitProbe::Absent,
        Err(_) => return DotGitProbe::Stop,
    };

    if meta.is_dir() {
        let Some(common_dir) = resolve_commondir(&dot_git) else {
            return DotGitProbe::Stop;
        };
        return DotGitProbe::Found(GitDirs {
            git_dir: dot_git,
            common_dir,
        });
    }

    if !meta.is_file() {
        return DotGitProbe::Stop;
    }

    let Some(content) = read_bounded_utf8(&dot_git) else {
        return DotGitProbe::Stop;
    };
    let Some(gitdir_raw) = parse_gitdir_pointer(&content) else {
        return DotGitProbe::Stop;
    };
    let Some(git_dir) = resolve_path_against(dir, gitdir_raw) else {
        return DotGitProbe::Stop;
    };
    if !fs::metadata(&git_dir).is_ok_and(|m| m.is_dir()) {
        return DotGitProbe::Stop;
    }
    let Some(common_dir) = resolve_commondir(&git_dir) else {
        return DotGitProbe::Stop;
    };
    DotGitProbe::Found(GitDirs {
        git_dir,
        common_dir,
    })
}

fn parse_gitdir_pointer(content: &str) -> Option<&str> {
    let mut lines = content.lines();
    let first = lines.next()?;
    if lines.any(|line| !line.trim().is_empty()) {
        return None;
    }
    let rest = first
        .trim_end_matches('\r')
        .strip_prefix("gitdir:")?
        .trim_start_matches([' ', '\t']);
    if rest.is_empty() { None } else { Some(rest) }
}

fn resolve_commondir(git_dir: &Path) -> Option<PathBuf> {
    let commondir_path = git_dir.join("commondir");
    let meta = match fs::metadata(&commondir_path) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Some(git_dir.to_path_buf()),
        Err(_) => return None,
    };
    if !meta.is_file() {
        return None;
    }
    let content = read_bounded_utf8(&commondir_path)?;
    let mut lines = content.lines();
    let first = lines.next()?.trim_end_matches('\r');
    if first.is_empty() || lines.any(|line| !line.trim().is_empty()) {
        return None;
    }
    let resolved = resolve_path_against(git_dir, first)?;
    fs::metadata(&resolved)
        .is_ok_and(|m| m.is_dir())
        .then_some(resolved)
}

fn resolve_path_against(base_dir: &Path, target: &str) -> Option<PathBuf> {
    if target.is_empty() || target.contains('\0') {
        return None;
    }
    if base_dir.is_absolute() {
        let base_str = base_dir.to_str()?;
        let norm_base = resolve_git_common_dir(base_str, None)?;
        let resolved = resolve_git_common_dir(target, Some(&norm_base))?;
        Some(PathBuf::from(resolved))
    } else if Path::new(target).is_absolute() {
        let resolved = resolve_git_common_dir(target, None)?;
        Some(PathBuf::from(resolved))
    } else {
        Some(base_dir.join(target))
    }
}

fn read_bounded_utf8(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let file = File::open(path).ok()?;
    let mut buf = Vec::new();
    file.take((MAX_GIT_FILE_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() > MAX_GIT_FILE_BYTES {
        return None;
    }
    let text = String::from_utf8(buf).ok()?;
    if text.contains('\0') {
        return None;
    }
    Some(text)
}

fn parse_head_branch(git_dir: &Path) -> Option<String> {
    let content = read_bounded_utf8(&git_dir.join("HEAD"))?;
    let first = content.lines().next()?.trim_end_matches('\r');
    let rest = first.strip_prefix("ref:")?.trim_start_matches([' ', '\t']);
    let branch = rest.strip_prefix("refs/heads/")?;
    is_valid_git_branch(branch).then(|| branch.to_string())
}

fn parse_origin_remote(common_dir: &Path) -> Option<String> {
    let content = read_bounded_utf8(&common_dir.join("config"))?;
    let mut in_origin = false;

    for raw_line in content.lines() {
        let trimmed = raw_line.trim_start_matches([' ', '\t']);
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }
        if trimmed.starts_with('[') {
            in_origin = is_remote_origin_section(trimmed);
            continue;
        }
        if !in_origin {
            continue;
        }
        if let Some((key, raw_val)) = trimmed.split_once('=') {
            let key_clean = key.trim_end_matches([' ', '\t']);
            if key_clean.eq_ignore_ascii_case("url") {
                let value = parse_git_config_value(raw_val)?;
                return sanitize_git_remote(&value);
            }
        }
    }

    None
}

fn is_remote_origin_section(line: &str) -> bool {
    let Some(rest) = line.strip_prefix('[') else {
        return false;
    };
    let mut in_quote = false;
    let mut escaped = false;
    let mut close_idx = None;

    for (idx, ch) in rest.char_indices() {
        if in_quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quote = false;
            }
        } else if ch == '"' {
            in_quote = true;
        } else if ch == ']' {
            close_idx = Some(idx);
            break;
        }
    }

    let Some(end) = close_idx else {
        return false;
    };
    let trailing = rest.get(end + 1..).unwrap_or("").trim();
    if !trailing.is_empty() && !trailing.starts_with('#') && !trailing.starts_with(';') {
        return false;
    }

    let header = rest.get(..end).unwrap_or("").trim();
    if let Some((sec, sub)) = header.split_once('.') {
        // Legacy Git syntax `[remote.origin]`.
        return sec.eq_ignore_ascii_case("remote") && sub == "origin";
    }

    let Some(after_remote) = header
        .get(..6)
        .filter(|prefix| prefix.eq_ignore_ascii_case("remote"))
        .and_then(|_| header.get(6..))
    else {
        return false;
    };
    let Some(first_ws) = after_remote.chars().next() else {
        return false;
    };
    if !matches!(first_ws, ' ' | '\t') {
        return false;
    }
    let sub_part = after_remote.trim();
    let Some(inner) = sub_part.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
        return false;
    };
    unescape_git_quoted(inner).as_deref() == Some("origin")
}

fn unescape_git_quoted(raw: &str) -> Option<String> {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            let next = chars.next()?;
            out.push(next);
        } else {
            out.push(ch);
        }
    }
    Some(out)
}

fn parse_git_config_value(raw: &str) -> Option<String> {
    let trimmed = raw.trim_start_matches([' ', '\t']).trim_end_matches('\r');
    let mut out = String::with_capacity(trimmed.len());
    let mut in_quote = false;
    let mut escaped = false;
    let mut unquoted_tail_ws = 0usize;

    for ch in trimmed.chars() {
        if escaped {
            let mapped = match ch {
                'n' => '\n',
                't' => '\t',
                'b' => '\u{0008}',
                other => other,
            };
            out.push(mapped);
            escaped = false;
            unquoted_tail_ws = 0;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == '"' {
            in_quote = !in_quote;
            unquoted_tail_ws = 0;
            continue;
        }
        if !in_quote && (ch == '#' || ch == ';') {
            break;
        }
        if !in_quote && matches!(ch, ' ' | '\t') {
            out.push(ch);
            unquoted_tail_ws += 1;
        } else {
            out.push(ch);
            unquoted_tail_ws = 0;
        }
    }

    if in_quote || escaped {
        return None;
    }
    if unquoted_tail_ws > 0 {
        let keep = out.len().saturating_sub(unquoted_tail_ws);
        out.truncate(keep);
    }
    if out.is_empty() { None } else { Some(out) }
}

/// Strip credentials from a Git remote URL via [`parse_git_remote`] while keeping a valid
/// syntax that `siltbed-store` parses back to the exact same canonical alias.
fn sanitize_git_remote(raw: &str) -> Option<String> {
    let parsed = parse_git_remote(raw)?;
    if redact(&parsed.without_userinfo)
        .ok()
        .is_none_or(|r| r.redaction_count() > 0)
        || redact(&parsed.normalized)
            .ok()
            .is_none_or(|r| r.redaction_count() > 0)
    {
        return None;
    }

    if parse_git_remote(&parsed.without_userinfo)
        .is_some_and(|reparsed| reparsed.normalized == parsed.normalized)
    {
        return Some(parsed.without_userinfo);
    }

    // Hosting-service `git@` locators (`git@host:org/repo` and `ssh://git@host/org/repo`) lose
    // their `git@` marker in `without_userinfo`; restore the non-secret `git@` user so the store
    // resolves the exact same normalized alias without carrying any credentials.
    let candidate = if let Some((scheme, rest)) = parsed.without_userinfo.split_once("://") {
        format!("{scheme}://git@{rest}")
    } else {
        format!("git@{}", parsed.without_userinfo)
    };
    parse_git_remote(&candidate)
        .is_some_and(|reparsed| reparsed.normalized == parsed.normalized)
        .then_some(candidate)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::fs;

    use super::*;

    fn map_env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        move |k: &str| map.get(k).cloned()
    }

    #[test]
    fn collects_regular_repo_from_nested_subdir_and_env() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("app");
        let git_dir = repo.join(".git");
        let nested = repo.join("crates/core/src");
        fs::create_dir_all(&git_dir).unwrap();
        fs::create_dir_all(&nested).unwrap();
        fs::write(git_dir.join("HEAD"), "ref: refs/heads/feat/m5-scene\n").unwrap();
        fs::write(
            git_dir.join("config"),
            "[core]\n\trepositoryformatversion = 0\n[remote \"origin\"]\n\turl = git@github.com:Org/App.git\n\tfetch = +refs/heads/*:refs/remotes/origin/*\n",
        )
        .unwrap();

        let env = map_env(&[
            ("T3CODE_THREAD_ID", "thr-42"),
            ("CLAUDE_CODE_SESSION_ID", "sess-claude-1"),
        ]);

        let real_nested = fs::canonicalize(&nested).unwrap();
        let real_git_dir = fs::canonicalize(&git_dir).unwrap();
        let claude = collect(Some(&nested), "claude_code", &env);
        assert_eq!(claude.provider, "claude_code");
        assert_eq!(claude.native_session_id.as_deref(), Some("sess-claude-1"));
        assert_eq!(claude.t3_thread_id.as_deref(), Some("thr-42"));
        assert_eq!(claude.cwd.as_deref(), real_nested.to_str());
        assert_eq!(claude.git_common_dir.as_deref(), real_git_dir.to_str());
        assert_eq!(
            claude.git_remote.as_deref(),
            Some("git@github.com:Org/App.git")
        );
        assert_eq!(
            claude
                .git_remote
                .as_deref()
                .and_then(parse_git_remote)
                .map(|p| p.normalized),
            Some("github.com/Org/App".to_string())
        );
        assert_eq!(claude.git_branch.as_deref(), Some("feat/m5-scene"));

        // CLAUDE_CODE_SESSION_ID is only collected for claude_code (§3.15).
        let codex = collect(Some(&nested), "codex", &env);
        assert_eq!(codex.provider, "codex");
        assert_eq!(codex.native_session_id, None);
        assert_eq!(codex.t3_thread_id.as_deref(), Some("thr-42"));
    }

    #[test]
    fn collects_worktree_commondir_config_and_worktree_head() {
        let tmp = tempfile::tempdir().unwrap();
        let main_git = tmp.path().join("main/.git");
        let wt_git = main_git.join("worktrees/wt1");
        let wt_root = tmp.path().join("wt1");
        fs::create_dir_all(&wt_git).unwrap();
        fs::create_dir_all(&wt_root).unwrap();

        fs::write(
            main_git.join("config"),
            "[remote \"origin\"]\n\turl = https://github.com/example/siltbed.git\n",
        )
        .unwrap();
        fs::write(main_git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(wt_git.join("commondir"), "../..\n").unwrap();
        fs::write(wt_git.join("HEAD"), "ref: refs/heads/worktree-branch\n").unwrap();
        fs::write(
            wt_root.join(".git"),
            format!("gitdir: {}\n", wt_git.display()),
        )
        .unwrap();

        let env = map_env(&[]);
        let ctx = collect(Some(&wt_root), "codex", &env);
        assert_eq!(ctx.git_common_dir.as_deref(), main_git.to_str());
        assert_eq!(
            ctx.git_remote.as_deref(),
            Some("https://github.com/example/siltbed.git")
        );
        assert_eq!(ctx.git_branch.as_deref(), Some("worktree-branch"));
    }

    #[test]
    fn collects_submodule_with_relative_gitdir_and_no_commondir() {
        let tmp = tempfile::tempdir().unwrap();
        let super_repo = tmp.path().join("super");
        let module_git = super_repo.join(".git/modules/sub");
        let sub_dir = super_repo.join("sub");
        fs::create_dir_all(&module_git).unwrap();
        fs::create_dir_all(&sub_dir).unwrap();

        fs::write(
            super_repo.join(".git/config"),
            "[remote \"origin\"]\n\turl = https://github.com/example/super.git\n",
        )
        .unwrap();
        fs::write(
            module_git.join("config"),
            "[remote \"origin\"]\n\turl = https://github.com/example/sub.git\n",
        )
        .unwrap();
        fs::write(module_git.join("HEAD"), "ref: refs/heads/sub-main\n").unwrap();
        fs::write(sub_dir.join(".git"), "gitdir: ../.git/modules/sub\n").unwrap();

        let env = map_env(&[]);
        let real_module_git = fs::canonicalize(&module_git).unwrap();
        let ctx = collect(Some(&sub_dir), "claude_code", &env);
        assert_eq!(ctx.git_common_dir.as_deref(), real_module_git.to_str());
        assert_eq!(
            ctx.git_remote.as_deref(),
            Some("https://github.com/example/sub.git")
        );
        assert_eq!(ctx.git_branch.as_deref(), Some("sub-main"));
    }

    #[test]
    fn handles_repo_without_remote_and_detached_head() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("local-only");
        let git_dir = repo.join(".git");
        fs::create_dir_all(&git_dir).unwrap();
        fs::write(
            git_dir.join("HEAD"),
            "0123456789abcdef0123456789abcdef01234567\n",
        )
        .unwrap();
        fs::write(git_dir.join("config"), "[core]\n\tbare = false\n").unwrap();

        let env = map_env(&[]);
        let real_git_dir = fs::canonicalize(&git_dir).unwrap();
        let ctx = collect(Some(&repo), "antigravity", &env);
        assert_eq!(ctx.git_common_dir.as_deref(), real_git_dir.to_str());
        assert_eq!(ctx.git_remote, None);
        assert_eq!(ctx.git_branch, None);
    }

    #[test]
    fn strips_credentials_from_http_and_ssh_remotes_and_drops_secret_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let env = map_env(&[]);

        // Case 1: HTTPS user:password@
        let r1 = tmp.path().join("r1");
        fs::create_dir_all(r1.join(".git")).unwrap();
        fs::write(
            r1.join(".git/config"),
            "[remote \"origin\"]\n\turl = https://alice:FakePass12345@github.com/team/repo.git\n",
        )
        .unwrap();
        let c1 = collect(Some(&r1), "codex", &env);
        assert_eq!(
            c1.git_remote.as_deref(),
            Some("https://github.com/team/repo.git")
        );
        assert!(!c1.git_remote.as_deref().unwrap().contains("FakePass"));
        assert!(!c1.git_remote.as_deref().unwrap().contains("alice"));

        // Case 2: ssh://git:secret@host:2222/team/repo.git
        let r2 = tmp.path().join("r2");
        fs::create_dir_all(r2.join(".git")).unwrap();
        fs::write(
            r2.join(".git/config"),
            "[remote \"origin\"]\n\turl = ssh://git:FakeSecret999@GitLab.Internal:2222/team/repo.git\n",
        )
        .unwrap();
        let c2 = collect(Some(&r2), "codex", &env);
        assert_eq!(
            c2.git_remote.as_deref(),
            Some("ssh://git@GitLab.Internal:2222/team/repo.git")
        );
        assert_eq!(
            c2.git_remote
                .as_deref()
                .and_then(parse_git_remote)
                .map(|p| p.normalized),
            Some("gitlab.internal:2222/team/repo".to_string())
        );

        // Case 3: token disguised as host -> rejected completely
        let r3 = tmp.path().join("r3");
        fs::create_dir_all(r3.join(".git")).unwrap();
        fs::write(
            r3.join(".git/config"),
            [
                "[remote \"origin\"]\n\turl = https://ghp_",
                "AbCdEfGhIjKlMnOpQrStUvWxYz0123456789/repo.git\n",
            ]
            .concat(),
        )
        .unwrap();
        let c3 = collect(Some(&r3), "codex", &env);
        assert_eq!(c3.git_remote, None);
    }

    #[test]
    fn corrupt_dot_git_stops_without_climbing_into_parent_repo() {
        let tmp = tempfile::tempdir().unwrap();
        let parent = tmp.path().join("outer");
        fs::create_dir_all(parent.join(".git")).unwrap();
        fs::write(
            parent.join(".git/config"),
            "[remote \"origin\"]\n\turl = https://github.com/outer/repo.git\n",
        )
        .unwrap();

        let broken = parent.join("broken");
        fs::create_dir_all(&broken).unwrap();
        fs::write(broken.join(".git"), "not a gitdir pointer\n").unwrap();

        let env = map_env(&[]);
        let real_broken = fs::canonicalize(&broken).unwrap();
        let ctx = collect(Some(&broken), "claude_code", &env);
        assert_eq!(ctx.cwd.as_deref(), real_broken.to_str());
        assert_eq!(ctx.git_common_dir, None);
        assert_eq!(ctx.git_remote, None);
        assert_eq!(ctx.git_branch, None);

        // Also test dangling gitdir target.
        let dangling = parent.join("dangling");
        fs::create_dir_all(&dangling).unwrap();
        fs::write(dangling.join(".git"), "gitdir: /nonexistent/path/xyz\n").unwrap();
        let ctx2 = collect(Some(&dangling), "claude_code", &env);
        assert_eq!(ctx2.git_common_dir, None);
    }

    #[test]
    fn oversized_git_files_over_64kib_are_ignored_safely() {
        let tmp = tempfile::tempdir().unwrap();
        let env = map_env(&[]);

        // Oversized config file: git_common_dir & HEAD still collected, remote omitted.
        let r1 = tmp.path().join("big-config");
        fs::create_dir_all(r1.join(".git")).unwrap();
        fs::write(r1.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        let big_config = format!(
            "[remote \"origin\"]\n\turl = https://github.com/org/repo.git\n# {}\n",
            "x".repeat(MAX_GIT_FILE_BYTES + 100)
        );
        fs::write(r1.join(".git/config"), big_config).unwrap();

        let c1 = collect(Some(&r1), "codex", &env);
        let real_r1_git = fs::canonicalize(r1.join(".git")).unwrap();
        assert_eq!(c1.git_common_dir.as_deref(), real_r1_git.to_str());
        assert_eq!(c1.git_remote, None);
        assert_eq!(c1.git_branch.as_deref(), Some("main"));

        // Oversized .git pointer file: treated as corrupt/unreadable.
        let r2 = tmp.path().join("big-dot-git");
        fs::create_dir_all(&r2).unwrap();
        fs::write(
            r2.join(".git"),
            format!("gitdir: /{}\n", "a".repeat(MAX_GIT_FILE_BYTES + 10)),
        )
        .unwrap();
        let c2 = collect(Some(&r2), "codex", &env);
        assert_eq!(c2.git_common_dir, None);

        // Oversized HEAD file: remote & common_dir still collected, branch omitted.
        let r3 = tmp.path().join("big-head");
        fs::create_dir_all(r3.join(".git")).unwrap();
        fs::write(
            r3.join(".git/HEAD"),
            format!("ref: refs/heads/{}\n", "b".repeat(MAX_GIT_FILE_BYTES + 10)),
        )
        .unwrap();
        fs::write(
            r3.join(".git/config"),
            "[remote \"origin\"]\n\turl = https://github.com/org/r3.git\n",
        )
        .unwrap();
        let c3 = collect(Some(&r3), "codex", &env);
        assert_eq!(c3.git_branch, None);
        assert_eq!(
            c3.git_remote.as_deref(),
            Some("https://github.com/org/r3.git")
        );
    }

    #[test]
    fn list_child_git_repos_finds_direct_children_only_when_not_in_repo_and_respects_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("ws");
        fs::create_dir_all(&workspace).unwrap();

        // Direct child repos (normal + worktree), plus a plain dir and a nested repo.
        fs::create_dir_all(workspace.join("repo-b/.git")).unwrap();
        fs::create_dir_all(workspace.join("repo-a/.git")).unwrap();
        fs::create_dir_all(workspace.join("plain/nested-repo/.git")).unwrap();
        fs::write(workspace.join("not-a-dir"), "hi").unwrap();

        // Broken child `.git` file is not counted as a repo.
        fs::create_dir_all(workspace.join("broken-child")).unwrap();
        fs::write(workspace.join("broken-child/.git"), "garbage").unwrap();

        let real_workspace = fs::canonicalize(&workspace).unwrap();
        let found = list_child_git_repos(&workspace, MAX_CHILD_REPO_CANDIDATES);
        assert_eq!(
            found,
            vec![real_workspace.join("repo-a"), real_workspace.join("repo-b")]
        );

        // Limit is respected after sorting.
        assert_eq!(
            list_child_git_repos(&workspace, 1),
            vec![real_workspace.join("repo-a")]
        );

        // Inside a repo, returns empty even if subdirectories contain `.git`.
        fs::create_dir_all(workspace.join(".git")).unwrap();
        assert_eq!(
            list_child_git_repos(&workspace, MAX_CHILD_REPO_CANDIDATES),
            Vec::<PathBuf>::new()
        );
    }

    #[test]
    fn infers_client_names_consistently() {
        assert_eq!(infer_client_name(Some("claude-code")), "claude_code");
        assert_eq!(infer_client_name(Some("Claude Desktop")), "claude_code");
        assert_eq!(infer_client_name(Some("codex-mcp-client")), "codex");
        assert_eq!(infer_client_name(Some("Antigravity")), "antigravity");
        assert_eq!(infer_client_name(Some("agy")), "antigravity");
        assert_eq!(infer_client_name(Some("some-other-editor")), "mcp_client");
        assert_eq!(infer_client_name(None), "mcp_client");
    }

    #[cfg(unix)]
    #[test]
    fn collect_resolves_symlink_into_other_repo_instead_of_parent_repo() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let repo_a = tmp.path().join("repo-a");
        let repo_b = tmp.path().join("repo-b");
        let b_src = repo_b.join("src");
        fs::create_dir_all(repo_a.join(".git")).unwrap();
        fs::create_dir_all(repo_b.join(".git")).unwrap();
        fs::create_dir_all(&b_src).unwrap();

        fs::write(repo_a.join(".git/HEAD"), "ref: refs/heads/branch-a\n").unwrap();
        fs::write(
            repo_a.join(".git/config"),
            "[remote \"origin\"]\n\turl = https://github.com/org/repo-a.git\n",
        )
        .unwrap();
        fs::write(repo_b.join(".git/HEAD"), "ref: refs/heads/branch-b\n").unwrap();
        fs::write(
            repo_b.join(".git/config"),
            "[remote \"origin\"]\n\turl = https://github.com/org/repo-b.git\n",
        )
        .unwrap();

        let linked = repo_a.join("linked");
        symlink(&b_src, &linked).unwrap();

        let real_b_src = fs::canonicalize(&b_src).unwrap();
        let real_b_git = fs::canonicalize(repo_b.join(".git")).unwrap();

        let env = map_env(&[]);
        let ctx = collect(Some(&linked), "claude_code", &env);
        assert_eq!(ctx.cwd.as_deref(), real_b_src.to_str());
        assert_eq!(ctx.git_common_dir.as_deref(), real_b_git.to_str());
        assert_eq!(
            ctx.git_remote.as_deref(),
            Some("https://github.com/org/repo-b.git")
        );
        assert_eq!(ctx.git_branch.as_deref(), Some("branch-b"));
    }

    #[cfg(unix)]
    #[test]
    fn collect_omits_cwd_and_git_when_path_cannot_be_resolved() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(
            repo.join(".git/config"),
            "[remote \"origin\"]\n\turl = https://github.com/org/repo.git\n",
        )
        .unwrap();

        let env = map_env(&[]);

        // Nonexistent child inside an existing repo must NOT guess the parent repo.
        let missing = repo.join("does-not-exist");
        let ctx_missing = collect(Some(&missing), "codex", &env);
        assert_eq!(ctx_missing.cwd, None);
        assert_eq!(ctx_missing.git_common_dir, None);
        assert_eq!(ctx_missing.git_remote, None);
        assert_eq!(ctx_missing.git_branch, None);

        // Dangling symlink inside an existing repo must NOT guess the parent repo.
        let dangling = repo.join("dangling");
        symlink(tmp.path().join("nope"), &dangling).unwrap();
        let ctx_dangling = collect(Some(&dangling), "codex", &env);
        assert_eq!(ctx_dangling.cwd, None);
        assert_eq!(ctx_dangling.git_common_dir, None);
        assert_eq!(ctx_dangling.git_remote, None);
        assert_eq!(ctx_dangling.git_branch, None);

        // Regular file is not a directory.
        let file_path = repo.join("file.txt");
        fs::write(&file_path, "hello").unwrap();
        let ctx_file = collect(Some(&file_path), "codex", &env);
        assert_eq!(ctx_file.cwd, None);
        assert_eq!(ctx_file.git_common_dir, None);

        // Unreachable directory due to missing permissions on parent.
        let locked = repo.join("locked");
        let inner = locked.join("inner");
        fs::create_dir_all(&inner).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        let ctx_locked = collect(Some(&inner), "codex", &env);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(ctx_locked.cwd, None);
        assert_eq!(ctx_locked.git_common_dir, None);
        assert_eq!(ctx_locked.git_remote, None);
        assert_eq!(ctx_locked.git_branch, None);
    }

    #[cfg(unix)]
    #[test]
    fn collect_preserves_dot_git_symlink_and_gitdir_symlink_behavior() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let env = map_env(&[]);

        // Case 1: `.git` itself is a symlink to a git directory.
        let actual_git = tmp.path().join("actual.git");
        let repo = tmp.path().join("repo-sym-git");
        fs::create_dir_all(&actual_git).unwrap();
        fs::create_dir_all(&repo).unwrap();
        fs::write(actual_git.join("HEAD"), "ref: refs/heads/sym-main\n").unwrap();
        fs::write(
            actual_git.join("config"),
            "[remote \"origin\"]\n\turl = https://github.com/org/sym-git.git\n",
        )
        .unwrap();
        symlink(&actual_git, repo.join(".git")).unwrap();

        let ctx1 = collect(Some(&repo), "claude_code", &env);
        let real_repo = fs::canonicalize(&repo).unwrap();
        assert_eq!(ctx1.cwd.as_deref(), real_repo.to_str());
        assert_eq!(
            ctx1.git_common_dir.as_deref(),
            real_repo.join(".git").to_str()
        );
        assert_eq!(
            ctx1.git_remote.as_deref(),
            Some("https://github.com/org/sym-git.git")
        );
        assert_eq!(ctx1.git_branch.as_deref(), Some("sym-main"));

        // Case 2: `.git` file has `gitdir:` pointing to a symlink to a worktree git dir.
        let main_git = tmp.path().join("main/.git");
        let wt_git = main_git.join("worktrees/wt1");
        let wt_git_link = tmp.path().join("wt-git-link");
        let wt_root = tmp.path().join("wt-root");
        fs::create_dir_all(&wt_git).unwrap();
        fs::create_dir_all(&wt_root).unwrap();
        fs::write(
            main_git.join("config"),
            "[remote \"origin\"]\n\turl = https://github.com/org/wt-sym.git\n",
        )
        .unwrap();
        fs::write(wt_git.join("HEAD"), "ref: refs/heads/wt-branch\n").unwrap();
        fs::write(
            wt_git.join("commondir"),
            format!("{}\n", fs::canonicalize(&main_git).unwrap().display()),
        )
        .unwrap();
        symlink(&wt_git, &wt_git_link).unwrap();
        fs::write(
            wt_root.join(".git"),
            format!("gitdir: {}\n", wt_git_link.display()),
        )
        .unwrap();

        let ctx2 = collect(Some(&wt_root), "codex", &env);
        let real_main_git = fs::canonicalize(&main_git).unwrap();
        assert_eq!(ctx2.git_common_dir.as_deref(), real_main_git.to_str());
        assert_eq!(
            ctx2.git_remote.as_deref(),
            Some("https://github.com/org/wt-sym.git")
        );
        assert_eq!(ctx2.git_branch.as_deref(), Some("wt-branch"));
    }

    #[cfg(unix)]
    #[test]
    fn list_child_git_repos_resolves_symlinks_and_rejects_unresolvable_paths() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        fs::create_dir_all(ws.join("r1/.git")).unwrap();
        fs::create_dir_all(ws.join("r2/.git")).unwrap();

        let ws_link = tmp.path().join("ws-link");
        symlink(&ws, &ws_link).unwrap();
        let real_ws = fs::canonicalize(&ws).unwrap();
        assert_eq!(
            list_child_git_repos(&ws_link, MAX_CHILD_REPO_CANDIDATES),
            vec![real_ws.join("r1"), real_ws.join("r2")]
        );

        // Symlink inside a repo must return empty even if the target has child repos.
        let outer = tmp.path().join("outer");
        fs::create_dir_all(outer.join(".git")).unwrap();
        fs::create_dir_all(outer.join("sub/c1/.git")).unwrap();
        fs::create_dir_all(outer.join("sub/c2/.git")).unwrap();
        let into_repo = tmp.path().join("into-repo");
        symlink(outer.join("sub"), &into_repo).unwrap();
        assert_eq!(
            list_child_git_repos(&into_repo, MAX_CHILD_REPO_CANDIDATES),
            Vec::<PathBuf>::new()
        );

        // Unresolvable path returns empty.
        assert_eq!(
            list_child_git_repos(&tmp.path().join("missing"), MAX_CHILD_REPO_CANDIDATES),
            Vec::<PathBuf>::new()
        );
    }

    #[cfg(unix)]
    #[test]
    fn list_child_git_repos_skips_home_and_root_without_scanning_children() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let fake_home = tmp.path().join("fake-home");
        fs::create_dir_all(fake_home.join("repo-a/.git")).unwrap();
        fs::create_dir_all(fake_home.join("repo-b/.git")).unwrap();

        // Direct match on fake home -> must not list children.
        assert_eq!(
            list_child_git_repos_with_home(&fake_home, Some(&fake_home), MAX_CHILD_REPO_CANDIDATES),
            Vec::<PathBuf>::new()
        );

        // Symlink to fake home -> must also not list children.
        let home_link = tmp.path().join("home-link");
        symlink(&fake_home, &home_link).unwrap();
        assert_eq!(
            list_child_git_repos_with_home(&home_link, Some(&fake_home), MAX_CHILD_REPO_CANDIDATES),
            Vec::<PathBuf>::new()
        );

        // Root `/` -> must not list children.
        assert_eq!(
            list_child_git_repos_with_home(
                Path::new("/"),
                Some(&fake_home),
                MAX_CHILD_REPO_CANDIDATES
            ),
            Vec::<PathBuf>::new()
        );

        // Subdirectory under fake home still scans normally.
        let sub = fake_home.join("projects");
        fs::create_dir_all(sub.join("r1/.git")).unwrap();
        fs::create_dir_all(sub.join("r2/.git")).unwrap();
        let real_sub = fs::canonicalize(&sub).unwrap();
        assert_eq!(
            list_child_git_repos_with_home(&sub, Some(&fake_home), MAX_CHILD_REPO_CANDIDATES),
            vec![real_sub.join("r1"), real_sub.join("r2")]
        );
    }
}
