//! Terminal capability checks, interactive prompts, and single-exit sanitized output (§3.15).
//!
//! All text rendered by human CLI commands passes through this module so control characters
//! (including ESC and C1 sequences), invisible formatters, and bidi overrides from stored
//! memory/transcript content can never manipulate the terminal display.

use std::io::{self, BufRead, IsTerminal, Write};
use std::process::ExitCode;

use siltbed_core::api::memory::SupersedeTargetSnapshot;
use siltbed_core::bootstrap::sanitize_control_and_invisible;

/// Stable error code printed when an approval or `--all` command runs without an interactive TTY.
pub const INTERACTIVE_TERMINAL_REQUIRED_CODE: &str = "interactive_terminal_required";

/// User choice when approving a memory version that has a pending supersede target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SupersedeChoice {
    ApproveAndSupersede,
    ApproveOnly,
    Cancel,
}

/// Returns `true` only when both stdin and stdout are attached to interactive terminals.
pub fn is_interactive() -> bool {
    io::stdin().is_terminal() && io::stdout().is_terminal()
}

/// Enforce the interactive TTY gate before reading target details or contacting `memoryd`.
pub fn require_interactive() -> Result<(), ExitCode> {
    if is_interactive() {
        return Ok(());
    }
    eprintln(&format!(
        "error: {INTERACTIVE_TERMINAL_REQUIRED_CODE}: this command requires an interactive terminal (stdin and stdout must both be terminals)"
    ));
    Err(ExitCode::FAILURE)
}

/// Strip invisible/bidi format characters and replace control characters (except `\n`) with spaces.
pub fn sanitize_for_terminal(text: &str) -> String {
    sanitize_control_and_invisible(text)
}

/// Sanitize text for single-line fields by also folding newlines into spaces.
pub fn sanitize_inline(text: &str) -> String {
    sanitize_for_terminal(text).replace('\n', " ")
}

/// Write sanitized text directly to stdout without appending a trailing newline.
pub fn print(text: &str) {
    let clean = sanitize_for_terminal(text);
    let mut out = io::stdout().lock();
    let _ = out.write_all(clean.as_bytes());
    let _ = out.flush();
}

/// Write a sanitized line to stdout.
pub fn println(text: &str) {
    let clean = sanitize_for_terminal(text);
    let mut out = io::stdout().lock();
    let _ = out.write_all(clean.as_bytes());
    let _ = out.write_all(b"\n");
    let _ = out.flush();
}

/// Write stored text of several lines, each marked, so that it cannot pass for our own output such as
/// a line saying that the evidence matched.
pub fn print_block(text: &str) {
    for line in sanitize_for_terminal(text).split('\n') {
        println(&format!("  | {line}"));
    }
}

/// Write an empty line to stdout.
pub fn blank_line() {
    let mut out = io::stdout().lock();
    let _ = out.write_all(b"\n");
    let _ = out.flush();
}

/// Write a sanitized line to stderr.
pub fn eprintln(text: &str) {
    let clean = sanitize_for_terminal(text);
    let mut err = io::stderr().lock();
    let _ = err.write_all(clean.as_bytes());
    let _ = err.write_all(b"\n");
    let _ = err.flush();
}

/// Display a sanitized prompt and read one trimmed line from stdin (`None` on EOF).
pub fn prompt_line(prompt: &str) -> io::Result<Option<String>> {
    print(prompt);
    let mut line = String::new();
    let read = io::stdin().lock().read_line(&mut line)?;
    if read == 0 {
        return Ok(None);
    }
    Ok(Some(line.trim().to_string()))
}

/// Ask a yes/no confirmation question; only explicit `y` or `yes` returns `Ok(true)`.
pub fn confirm_yes(prompt: &str) -> io::Result<bool> {
    let Some(answer) = prompt_line(&format!("{prompt} [y/N]: "))? else {
        return Ok(false);
    };
    Ok(matches!(answer.to_ascii_lowercase().as_str(), "y" | "yes"))
}

/// Require the user to type `expected` verbatim (after trimming surrounding whitespace).
pub fn confirm_word(prompt: &str, expected: &str) -> io::Result<bool> {
    let Some(answer) = prompt_line(&format!("{prompt} "))? else {
        return Ok(false);
    };
    Ok(answer == expected)
}

/// Read one secret line without echoing characters when stdin is a terminal, or read one line
/// directly when stdin is redirected/piped (§4.7).
pub fn prompt_secret_line(prompt: &str) -> io::Result<Option<String>> {
    if io::stdin().is_terminal() {
        let mut err = io::stderr().lock();
        let clean = sanitize_for_terminal(prompt);
        err.write_all(clean.as_bytes())?;
        err.flush()?;
        drop(err);

        let echo_guard = disable_stdin_echo()?;
        let mut line = String::new();
        let read = io::stdin().lock().read_line(&mut line)?;
        drop(echo_guard);
        let mut err = io::stderr().lock();
        let _ = err.write_all(b"\n");
        let _ = err.flush();
        if read == 0 {
            return Ok(None);
        }
        Ok(Some(line.trim_end_matches(['\r', '\n']).to_owned()))
    } else {
        let mut line = String::new();
        let read = io::stdin().lock().read_line(&mut line)?;
        if read == 0 {
            return Ok(None);
        }
        Ok(Some(line.trim_end_matches(['\r', '\n']).to_owned()))
    }
}

#[cfg(unix)]
struct EchoGuard {
    fd: libc::c_int,
    original: libc::termios,
}

#[cfg(unix)]
impl Drop for EchoGuard {
    fn drop(&mut self) {
        #[allow(unsafe_code)]
        unsafe {
            let _ = libc::tcsetattr(self.fd, libc::TCSANOW, &raw const self.original);
        }
    }
}

#[cfg(unix)]
fn disable_stdin_echo() -> io::Result<EchoGuard> {
    use std::os::fd::AsRawFd;

    let fd = io::stdin().as_raw_fd();
    let mut termios = std::mem::MaybeUninit::<libc::termios>::zeroed();
    #[allow(unsafe_code)]
    let rc = unsafe { libc::tcgetattr(fd, termios.as_mut_ptr()) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    #[allow(unsafe_code)]
    let original = unsafe { termios.assume_init() };
    let mut no_echo = original;
    no_echo.c_lflag &= !libc::ECHO;
    #[allow(unsafe_code)]
    let rc = unsafe { libc::tcsetattr(fd, libc::TCSANOW, &raw const no_echo) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(EchoGuard { fd, original })
}

#[cfg(not(unix))]
fn disable_stdin_echo() -> io::Result<()> {
    Ok(())
}

/// Prompt separately for approving with supersede vs approving only (declining supersede).
pub fn prompt_supersede_decision(target: &SupersedeTargetSnapshot) -> io::Result<SupersedeChoice> {
    if let Some(winner) = target.superseded_by.as_ref() {
        println(&format!(
            "Note: supersede target {} is already superseded by {}.",
            target.memory_id, winner
        ));
    }
    let prompt =
        "Choose action: [a]pprove and supersede / [o]nly approve (decline supersede) / [c]ancel: ";
    let Some(answer) = prompt_line(prompt)? else {
        return Ok(SupersedeChoice::Cancel);
    };
    match answer.to_ascii_lowercase().as_str() {
        "a" | "approve-and-supersede" => Ok(SupersedeChoice::ApproveAndSupersede),
        "o" | "only" | "approve-only" => Ok(SupersedeChoice::ApproveOnly),
        _ => Ok(SupersedeChoice::Cancel),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_strips_escape_c1_bidi_and_invisible_while_preserving_newlines() {
        let dirty =
            "safe\n\x1b[31mRED\x1b[0m\u{009B}2J\x07\r\u{202E}evil\u{200B}\u{FEFF}\u{2066}ok";
        let clean = sanitize_for_terminal(dirty);
        assert!(clean.contains("safe\n"));
        assert!(!clean.contains('\x1b'));
        assert!(!clean.contains('\u{009B}'));
        assert!(!clean.contains('\x07'));
        assert!(!clean.contains('\r'));
        assert!(!clean.contains('\u{202E}'));
        assert!(!clean.contains('\u{200B}'));
        assert!(!clean.contains('\u{FEFF}'));
        assert!(!clean.contains('\u{2066}'));
        assert!(clean.contains("RED"));
        assert!(clean.contains("evil"));
        assert!(clean.contains("ok"));
    }

    #[test]
    fn sanitize_inline_folds_newlines_to_spaces() {
        let dirty = "line1\nline2\r\n\x1b[1mline3";
        let clean = sanitize_inline(dirty);
        assert!(!clean.contains('\n'));
        assert!(!clean.contains('\r'));
        assert!(!clean.contains('\x1b'));
        assert!(clean.contains("line1 line2"));
        assert!(clean.contains("line3"));
    }
}
