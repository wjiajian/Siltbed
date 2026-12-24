//! `silt hook session-start --client <name>` lifecycle hook handler (§3.15, `VENDOR_FORMATS.md` §5).
//!
//! Guarantees:
//! - Replaces the panic hook with a silent no-op and catches panics so hook always exits 0
//!   with empty stderr.
//! - Spawns a dedicated watchdog thread immediately on entry enforcing a hard 1.5 s wall-clock
//!   budget from the start of `main()`; any stall (stdin, Git metadata, daemon RPC, or blocked
//!   stdout pipe) still exits with status 0 at the deadline.
//! - Assembles the full JSON output line in memory before a single write to stdout.
//! - Any `silt daemon --detached` spawned on demand keeps running independently after hook exit.

use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::panic::{self, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use siltbed_api::agent::AgentClient;
use siltbed_api::scene::collect_from_process;
use siltbed_core::api::agent::AgentBootstrapRequest;
use siltbed_core::api::rpc::BootstrapProjectSelector;
use siltbed_core::model::is_valid_provider;
use siltbed_core::paths::{SILTBED_HOME_ENV, SiltbedPaths};

const HOOK_TOTAL_TIMEOUT: Duration = Duration::from_millis(1_500);
const MAX_HOOK_STDIN_BYTES: usize = 64 * 1024;

#[derive(Debug, Deserialize)]
struct SessionStartInput {
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    source: Option<String>,
    #[serde(default)]
    hook_event_name: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct HookOutput {
    hook_specific_output: HookSpecificOutput,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct HookSpecificOutput {
    hook_event_name: &'static str,
    additional_context: String,
}

/// Execute the `silt hook` command and terminate the process with exit code 0.
pub(crate) fn run_and_exit(started_at: Instant) -> ! {
    // Silence panic output from any thread before starting work (§3.15).
    panic::set_hook(Box::new(|_| {}));

    let deadline = started_at + HOOK_TOTAL_TIMEOUT;
    if spawn_watchdog(deadline).is_err() {
        hard_exit_zero();
    }

    let output = run_catching_panics(|| {
        let args: Vec<OsString> = std::env::args_os().skip(2).collect();
        run_session_start(&args, deadline)
    });

    if let Some(mut payload) = output {
        // Assemble the full line in memory before a single write so only the kernel pipe can split it.
        payload.push('\n');
        let _ = run_catching_panics(|| {
            let mut stdout = io::stdout().lock();
            if stdout.write_all(payload.as_bytes()).is_ok() {
                let _ = stdout.flush();
            }
            None
        });
    }

    // Exit immediately without waiting for the watchdog or any detached stdin reader thread.
    hard_exit_zero();
}

fn spawn_watchdog(deadline: Instant) -> io::Result<()> {
    std::thread::Builder::new()
        .name("silt-hook-watchdog".to_string())
        .spawn(move || {
            while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
                if remaining.is_zero() {
                    break;
                }
                std::thread::sleep(remaining);
            }
            hard_exit_zero();
        })
        .map(|_| ())
}

fn run_catching_panics<F>(work: F) -> Option<String>
where
    F: FnOnce() -> Option<String>,
{
    panic::catch_unwind(AssertUnwindSafe(work)).ok().flatten()
}

/// Terminate the process with exit code 0 without acquiring libc stdio/atexit locks, so the
/// watchdog can safely exit even while the main thread is blocked inside `stdout.write_all`.
fn hard_exit_zero() -> ! {
    #[cfg(unix)]
    {
        // SAFETY: `_exit` is async-signal-safe and thread-safe and terminates with status 0.
        #[allow(unsafe_code)]
        unsafe {
            libc::_exit(0);
        }
    }
    #[cfg(not(unix))]
    {
        std::process::exit(0);
    }
}

fn run_session_start(args: &[OsString], deadline: Instant) -> Option<String> {
    let client = parse_session_start_client(args)?;
    let stdin_bytes = read_stdin_bounded(deadline)?;
    let input = parse_session_start_input(&stdin_bytes)?;

    let paths = resolve_paths()?;
    let cwd = input
        .cwd
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok());

    let mut context = collect_from_process(cwd.as_deref(), &client);
    if let Some(sid) = input.session_id.filter(|s| !s.is_empty()) {
        context.native_session_id = Some(sid);
    }

    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return None;
    }

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;

    let mut api_client = AgentClient::new(paths)
        .with_spawn_timeout(remaining)
        .with_request_timeout(remaining);
    if let Ok(exe) = std::env::current_exe() {
        api_client = api_client.with_daemon_executable(exe);
    }

    let req = AgentBootstrapRequest {
        context,
        project: BootstrapProjectSelector::Current,
        token_budget: None,
    };

    let resp = runtime.block_on(async {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return None;
        }
        tokio::time::timeout(rem, api_client.bootstrap(&req))
            .await
            .ok()?
            .ok()
    })?;

    if resp.text.is_empty() {
        return None;
    }

    format_session_start_output(resp.text)
}

fn parse_session_start_client(args: &[OsString]) -> Option<String> {
    let mut iter = args.iter();
    let event = iter.next()?.to_str()?;
    if event != "session-start" {
        return None;
    }

    let mut client: Option<String> = None;
    while let Some(raw) = iter.next() {
        let flag = raw.to_str()?;
        let val = if flag == "--client" {
            iter.next()?.to_str()?
        } else {
            flag.strip_prefix("--client=")?
        };
        if client.is_some() || !is_valid_provider(val) {
            return None;
        }
        client = Some(val.to_string());
    }

    client
}

fn read_stdin_bounded(deadline: Instant) -> Option<Vec<u8>> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return None;
    }

    let (tx, rx) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let res = io::stdin()
            .take((MAX_HOOK_STDIN_BYTES + 1) as u64)
            .read_to_end(&mut buf);
        let payload = match res {
            Ok(_) if !buf.is_empty() && buf.len() <= MAX_HOOK_STDIN_BYTES => Some(buf),
            _ => None,
        };
        let _ = tx.send(payload);
    });

    rx.recv_timeout(remaining).ok().flatten()
}

fn parse_session_start_input(bytes: &[u8]) -> Option<SessionStartInput> {
    let value: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    if !value.is_object() {
        return None;
    }
    let parsed: SessionStartInput = serde_json::from_value(value).ok()?;
    if let Some(name) = parsed.hook_event_name.as_deref()
        && !name.is_empty()
        && name != "SessionStart"
    {
        return None;
    }
    Some(parsed)
}

fn format_session_start_output(additional_context: String) -> Option<String> {
    if additional_context.is_empty() {
        return None;
    }
    let payload = HookOutput {
        hook_specific_output: HookSpecificOutput {
            hook_event_name: "SessionStart",
            additional_context,
        },
    };
    serde_json::to_string(&payload).ok()
}

fn resolve_paths() -> Option<SiltbedPaths> {
    let custom = std::env::var(SILTBED_HOME_ENV).ok();
    let home = std::env::var("HOME").ok();
    SiltbedPaths::resolve_from_env(custom.as_deref(), home.as_deref()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os_args(list: &[&str]) -> Vec<OsString> {
        list.iter().map(OsString::from).collect()
    }

    #[test]
    fn parses_valid_session_start_args_and_rejects_malformed_ones() {
        assert_eq!(
            parse_session_start_client(&os_args(&["session-start", "--client", "claude_code"])),
            Some("claude_code".to_string())
        );
        assert_eq!(
            parse_session_start_client(&os_args(&["session-start", "--client=codex"])),
            Some("codex".to_string())
        );

        for bad in [
            &[][..],
            &["session-start"][..],
            &["session-start", "--client"][..],
            &["session-start", "--client", "BadClient"][..],
            &["session-start", "--client", "codex", "--extra"][..],
            &["session-start", "--client", "codex", "--client", "codex"][..],
            &["unknown-event", "--client", "codex"][..],
        ] {
            assert_eq!(parse_session_start_client(&os_args(bad)), None, "{bad:?}");
        }
    }

    #[test]
    fn parses_session_start_stdin_with_unknown_source_and_vendor_extras() {
        let codex = br#"{"session_id":"s1","cwd":"/tmp/app","source":"future_mode","transcript_path":null,"hook_event_name":"SessionStart","model":"gpt-x","permission_mode":"auto"}"#;
        let parsed = parse_session_start_input(codex).expect("valid codex input");
        assert_eq!(parsed.session_id.as_deref(), Some("s1"));
        assert_eq!(parsed.cwd.as_deref(), Some("/tmp/app"));

        assert!(parse_session_start_input(b"not json").is_none());
        assert!(parse_session_start_input(b"[]").is_none());
        assert!(parse_session_start_input(br#"{"hook_event_name":"Stop"}"#).is_none());
    }

    #[test]
    fn formats_expected_hook_json_envelope() {
        let json = format_session_start_output("<siltbed_memory>\nhi\n</siltbed_memory>".into())
            .expect("json");
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(
            parsed["hookSpecificOutput"]["hookEventName"],
            serde_json::json!("SessionStart")
        );
        assert_eq!(
            parsed["hookSpecificOutput"]["additionalContext"],
            serde_json::json!("<siltbed_memory>\nhi\n</siltbed_memory>")
        );
        assert!(format_session_start_output(String::new()).is_none());
    }

    #[test]
    fn catches_panics_and_returns_none() {
        let out = run_catching_panics(|| -> Option<String> {
            panic!("simulated hook panic");
        });
        assert_eq!(out, None);

        let ok = run_catching_panics(|| Some("ok".to_string()));
        assert_eq!(ok.as_deref(), Some("ok"));
    }
}
