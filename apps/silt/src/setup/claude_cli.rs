//! Subprocess wrapper for `claude mcp get|add|remove` with `PATH` lookup and a
//! 20-second hard timeout.

use std::ffi::OsStr;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use super::plan::ClaudeMcpProbe;

/// Hard wall-clock limit for each `claude mcp ...` subprocess call.
pub const CLAUDE_CLI_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_CLI_OUTPUT_BYTES: usize = 64 * 1024;
const EXPECTED_CLAUDE_MCP_ARGS_STR: &str = "mcp --client claude_code";

/// Classification of a `claude mcp get siltbed` exit-0 stdout payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaudeMcpEntryState {
    /// User-scoped stdio server with exact command & args and no extra fields besides optional `Status`.
    Exact,
    /// Same command & args, but non-user scope, non-stdio type, or extra/unrecognized settings exist.
    ModifiedSameCommand,
    /// Configured command or args differ from Siltbed's expected invocation.
    DifferentCommand,
    /// Output format could not be recognized as a `siltbed:` entry block.
    Unrecognized,
}

/// Locate an executable named `program` on `path_var` (no shell involved).
pub fn find_in_path(program: &str, path_var: Option<&OsStr>) -> Option<PathBuf> {
    let path_var = path_var?;
    for dir in std::env::split_paths(path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(program);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

/// Check whether `path` resolves to an existing regular file with execute permission.
pub fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.file_type().is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Probe whether `claude mcp get siltbed` already exists and whether its command
/// matches Siltbed's expected command.
pub fn probe_claude_mcp(claude_bin: Option<&Path>, silt_bin: &str) -> ClaudeMcpProbe {
    let Some(claude_bin) = claude_bin else {
        return ClaudeMcpProbe::CliNotFound;
    };

    let res = match run_command_with_timeout(
        claude_bin,
        &["mcp", "get", "siltbed"],
        CLAUDE_CLI_TIMEOUT,
        "`claude`",
    ) {
        Ok(r) => r,
        Err(detail) => return ClaudeMcpProbe::Error { detail },
    };

    if res.timed_out {
        return ClaudeMcpProbe::Error {
            detail: String::from("`claude mcp get siltbed` timed out after 20s"),
        };
    }

    match res.exit_code {
        Some(0) => match classify_claude_mcp_get(&res.stdout, silt_bin) {
            ClaudeMcpEntryState::Exact => ClaudeMcpProbe::MatchesExact,
            ClaudeMcpEntryState::ModifiedSameCommand => ClaudeMcpProbe::ModifiedSameCommand {
                detail: String::from(
                    "existing `siltbed` MCP entry in Claude Code was modified; not removing automatically",
                ),
            },
            ClaudeMcpEntryState::DifferentCommand => ClaudeMcpProbe::Conflict {
                detail: String::from(
                    "existing `siltbed` MCP entry in Claude Code uses a different command",
                ),
            },
            ClaudeMcpEntryState::Unrecognized => ClaudeMcpProbe::Conflict {
                detail: String::from(
                    "existing `siltbed` MCP entry in Claude Code has unrecognized output; treating as modified",
                ),
            },
        },
        Some(126 | 127) => ClaudeMcpProbe::Error {
            detail: String::from("`claude` executable could not be invoked"),
        },
        Some(code) => {
            if is_claude_mcp_not_found(&res.stdout, &res.stderr) {
                ClaudeMcpProbe::Absent
            } else {
                ClaudeMcpProbe::Error {
                    detail: format!("`claude mcp get siltbed` exited with status {code}"),
                }
            }
        }
        None => ClaudeMcpProbe::Error {
            detail: String::from("`claude mcp get siltbed` terminated by signal"),
        },
    }
}

fn is_claude_mcp_not_found(stdout: &str, stderr: &str) -> bool {
    stdout.contains("No MCP server named") || stderr.contains("No MCP server named")
}

/// Register Siltbed in Claude Code via `claude mcp add --scope user`.
pub fn run_claude_mcp_add(claude_bin: &Path, silt_bin: &str) -> Result<(), String> {
    let args = [
        "mcp",
        "add",
        "--scope",
        "user",
        "siltbed",
        "--",
        silt_bin,
        "mcp",
        "--client",
        "claude_code",
    ];
    let res = run_command_with_timeout(claude_bin, &args, CLAUDE_CLI_TIMEOUT, "`claude`")?;
    if res.timed_out {
        return Err(String::from("`claude mcp add` timed out after 20s"));
    }
    match res.exit_code {
        Some(0) => Ok(()),
        Some(code) => Err(format!("`claude mcp add` exited with status {code}")),
        None => Err(String::from("`claude mcp add` terminated by signal")),
    }
}

/// Remove Siltbed from Claude Code via `claude mcp remove --scope user siltbed`.
pub fn run_claude_mcp_remove(claude_bin: &Path) -> Result<(), String> {
    let args = ["mcp", "remove", "--scope", "user", "siltbed"];
    let res = run_command_with_timeout(claude_bin, &args, CLAUDE_CLI_TIMEOUT, "`claude`")?;
    if res.timed_out {
        return Err(String::from("`claude mcp remove` timed out after 20s"));
    }
    match res.exit_code {
        Some(0) => Ok(()),
        Some(code) => Err(format!("`claude mcp remove` exited with status {code}")),
        None => Err(String::from("`claude mcp remove` terminated by signal")),
    }
}

#[derive(Default)]
struct ParsedClaudeMcpFields<'a> {
    scope: Option<&'a str>,
    server_type: Option<&'a str>,
    command: Option<&'a str>,
    args: Option<&'a str>,
    has_status: bool,
    has_extra_or_unknown: bool,
}

impl<'a> ParsedClaudeMcpFields<'a> {
    fn parse_field_line(&mut self, trimmed_start: &'a str) {
        let Some((raw_key, raw_val)) = trimmed_start.split_once(':') else {
            self.has_extra_or_unknown = true;
            return;
        };
        let key = raw_key.trim().to_ascii_lowercase();
        let val = raw_val.strip_prefix(' ').unwrap_or(raw_val);
        match key.as_str() {
            "scope" => set_once(&mut self.scope, val.trim(), &mut self.has_extra_or_unknown),
            "status" => {
                if self.has_status {
                    self.has_extra_or_unknown = true;
                } else {
                    self.has_status = true;
                }
            }
            "type" => set_once(
                &mut self.server_type,
                val.trim(),
                &mut self.has_extra_or_unknown,
            ),
            "command" => set_once(&mut self.command, val, &mut self.has_extra_or_unknown),
            "args" => set_once(&mut self.args, val, &mut self.has_extra_or_unknown),
            _ => self.has_extra_or_unknown = true,
        }
    }
}

fn set_once<'a>(slot: &mut Option<&'a str>, val: &'a str, dup_flag: &mut bool) {
    if slot.is_some() {
        *dup_flag = true;
    } else {
        *slot = Some(val);
    }
}

/// Classify the output of `claude mcp get siltbed` (exit code 0).
///
/// Matches Claude CLI 2.1+ key-value output without shell-splitting `Command:`
/// (preserving spaces in binary paths) and compares `Args:` unquoted. Any extra
/// field such as `Environment:`, non-user scope, non-stdio type, or unrecognized
/// line prevents an `Exact` match so uninstall will never delete user-customized
/// entries. Never returns raw output so environment variable values cannot leak.
pub fn classify_claude_mcp_get(stdout: &str, silt_bin: &str) -> ClaudeMcpEntryState {
    let mut lines = stdout.lines().map(|l| l.trim_end_matches('\r')).peekable();
    while lines.peek().is_some_and(|line| line.trim().is_empty()) {
        let _ = lines.next();
    }

    if lines.next() != Some("siltbed:") {
        return ClaudeMcpEntryState::Unrecognized;
    }

    let mut field_indent: Option<usize> = None;
    let mut in_footer = false;
    let mut fields = ParsedClaudeMcpFields::default();

    for line in lines {
        if line.trim().is_empty() {
            continue;
        }
        let indent = line.len() - line.trim_start_matches(' ').len();
        if indent == 0 {
            if line.starts_with("To remove this server, run:") {
                in_footer = true;
            } else {
                fields.has_extra_or_unknown = true;
            }
            continue;
        }
        if in_footer || indent != *field_indent.get_or_insert(indent) {
            fields.has_extra_or_unknown = true;
            continue;
        }
        fields.parse_field_line(line.trim_start_matches(' '));
    }

    let Some(cmd_val) = fields.command else {
        return ClaudeMcpEntryState::Unrecognized;
    };
    if cmd_val != silt_bin || fields.args != Some(EXPECTED_CLAUDE_MCP_ARGS_STR) {
        return ClaudeMcpEntryState::DifferentCommand;
    }

    let scope_is_user = fields.scope.is_some_and(is_user_scope);
    let type_is_stdio = fields
        .server_type
        .is_some_and(|t| t.eq_ignore_ascii_case("stdio"));
    if scope_is_user && type_is_stdio && !fields.has_extra_or_unknown {
        ClaudeMcpEntryState::Exact
    } else {
        ClaudeMcpEntryState::ModifiedSameCommand
    }
}

fn is_user_scope(val: &str) -> bool {
    let lower = val.trim().to_ascii_lowercase();
    lower == "user"
        || lower == "user config"
        || lower.starts_with("user config ")
        || lower.starts_with("user config(")
}

pub(crate) struct CommandResult {
    pub(crate) exit_code: Option<i32>,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
    pub(crate) timed_out: bool,
}

pub(crate) fn run_command_with_timeout(
    exe: &Path,
    args: &[&str],
    timeout: Duration,
    label: &str,
) -> Result<CommandResult, String> {
    let mut child = Command::new(exe)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("failed to spawn {label}: {}", err.kind()))?;

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let stdout_handle = std::thread::spawn(move || read_capped(stdout_pipe));
    let stderr_handle = std::thread::spawn(move || read_capped(stderr_pipe));

    let start = Instant::now();
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                let elapsed = start.elapsed();
                if elapsed >= timeout {
                    timed_out = true;
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                let step = if elapsed < Duration::from_millis(100) {
                    Duration::from_millis(5)
                } else {
                    Duration::from_millis(25)
                };
                std::thread::sleep(step.min(timeout.saturating_sub(elapsed)));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_handle.join();
                let _ = stderr_handle.join();
                return Err(format!("failed waiting on {label}: {}", err.kind()));
            }
        }
    };

    let stdout_bytes = stdout_handle.join().unwrap_or_default();
    let stderr_bytes = stderr_handle.join().unwrap_or_default();
    let stdout = String::from_utf8_lossy(&stdout_bytes).into_owned();
    let stderr = String::from_utf8_lossy(&stderr_bytes).into_owned();

    Ok(CommandResult {
        exit_code: status.and_then(|s| s.code()),
        stdout,
        stderr,
        timed_out,
    })
}

fn read_capped<R: Read>(pipe: Option<R>) -> Vec<u8> {
    let Some(mut pipe) = pipe else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut buf = [0_u8; 4096];
    loop {
        match pipe.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let remaining = MAX_CLI_OUTPUT_BYTES.saturating_sub(out.len());
                if remaining > 0 {
                    let take = n.min(remaining);
                    if let Some(slice) = buf.get(..take) {
                        out.extend_from_slice(slice);
                    }
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_exact_modified_different_and_unrecognized_claude_mcp_get() {
        let silt = "/bin/with space/x";

        let exact_real = format!(
            "siltbed:\n  Scope: User config (available in all your projects)\n  Status: - Not checked (folder not trusted; run `claude` here)\n  Type: stdio\n  Command: {silt}\n  Args: mcp --client claude_code\n\nTo remove this server, run: claude mcp remove siltbed -s user\n"
        );
        assert_eq!(
            classify_claude_mcp_get(&exact_real, silt),
            ClaudeMcpEntryState::Exact
        );

        let exact_minimal = format!(
            "siltbed:\n  Scope: User config\n  Type: stdio\n  Command: {silt}\n  Args: mcp --client claude_code\n"
        );
        assert_eq!(
            classify_claude_mcp_get(&exact_minimal, silt),
            ClaudeMcpEntryState::Exact
        );

        let with_env = format!(
            "siltbed:\n  Scope: User config (available in all your projects)\n  Status: - Not checked (folder not trusted; run `claude` here)\n  Type: stdio\n  Command: {silt}\n  Args: mcp --client claude_code\n  Environment:\n    FOO=bar\n\nTo remove this server, run: claude mcp remove siltbed -s user\n"
        );
        assert_eq!(
            classify_claude_mcp_get(&with_env, silt),
            ClaudeMcpEntryState::ModifiedSameCommand
        );

        let wrong_scope = format!(
            "siltbed:\n  Scope: Project config (shared via .mcp.json)\n  Type: stdio\n  Command: {silt}\n  Args: mcp --client claude_code\n"
        );
        assert_eq!(
            classify_claude_mcp_get(&wrong_scope, silt),
            ClaudeMcpEntryState::ModifiedSameCommand
        );

        let wrong_type = format!(
            "siltbed:\n  Scope: User config\n  Type: http\n  Command: {silt}\n  Args: mcp --client claude_code\n"
        );
        assert_eq!(
            classify_claude_mcp_get(&wrong_type, silt),
            ClaudeMcpEntryState::ModifiedSameCommand
        );

        let extra_field = format!(
            "siltbed:\n  Scope: User config\n  Type: stdio\n  Command: {silt}\n  Args: mcp --client claude_code\n  Headers: X-Test=1\n"
        );
        assert_eq!(
            classify_claude_mcp_get(&extra_field, silt),
            ClaudeMcpEntryState::ModifiedSameCommand
        );

        let different_cmd = "siltbed:\n  Scope: User config\n  Type: stdio\n  Command: /usr/local/bin/other-mcp\n  Args: serve\n";
        assert_eq!(
            classify_claude_mcp_get(different_cmd, silt),
            ClaudeMcpEntryState::DifferentCommand
        );

        let unrecognized = "some totally unrecognized output\n";
        assert_eq!(
            classify_claude_mcp_get(unrecognized, silt),
            ClaudeMcpEntryState::Unrecognized
        );
    }

    #[test]
    fn handles_spaces_and_quotes_in_claude_mcp_get_output() {
        let weird = "/tmp/my 'dir' $HOME/.siltbed/bin/silt";
        let kv = format!(
            "siltbed:\n  Scope: User config (available in all your projects)\n  Type: stdio\n  Command: {weird}\n  Args: mcp --client claude_code\n"
        );
        assert_eq!(
            classify_claude_mcp_get(&kv, weird),
            ClaudeMcpEntryState::Exact
        );
    }
}
