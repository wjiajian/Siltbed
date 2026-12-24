//! POSIX shell quoting and command tokenization helpers for `silt setup`.

use std::ffi::OsStr;
use std::path::Path;

/// Quote `arg` so a POSIX `/bin/sh` passes it verbatim as a single argv word.
///
/// Safe ASCII path tokens are left unquoted for readability; anything containing
/// whitespace, quotes, `$`, backticks, glob characters, or non-ASCII bytes is
/// wrapped in single quotes with embedded `'` escaped as `'\''`.
pub fn shell_quote(arg: &str) -> String {
    if arg.is_empty() {
        return String::from("''");
    }
    let is_safe = arg.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'_' | b'.' | b'/' | b':' | b'@' | b'%' | b'+' | b'=' | b',' | b'-'
            )
    });
    if is_safe {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('\'');
    for ch in arg.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// Format the `SessionStart` hook command string written into client configs.
pub fn format_hook_command(silt_bin: &str, client: &str) -> String {
    format!(
        "{} hook session-start --client {client}",
        shell_quote(silt_bin)
    )
}

/// Format the manual `claude mcp add` command printed when `claude` is not on `PATH`.
pub fn format_manual_claude_mcp_add(silt_bin: &str) -> String {
    format!(
        "claude mcp add --scope user siltbed -- {} mcp --client claude_code",
        shell_quote(silt_bin)
    )
}

/// Format the manual `claude mcp remove` command printed when `claude` is not on `PATH`.
pub fn format_manual_claude_mcp_remove() -> &'static str {
    "claude mcp remove --scope user siltbed"
}

/// Split a simple POSIX shell command line into words.
///
/// Returns `None` if a quote is unclosed or a trailing backslash is dangling.
pub fn split_shell_words(cmd: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut in_word = false;
    let mut chars = cmd.chars().peekable();

    while let Some(ch) = chars.next() {
        match ch {
            c if c.is_ascii_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut current));
                    in_word = false;
                }
            }
            '\'' => {
                in_word = true;
                let mut closed = false;
                for inner in chars.by_ref() {
                    if inner == '\'' {
                        closed = true;
                        break;
                    }
                    current.push(inner);
                }
                if !closed {
                    return None;
                }
            }
            '"' => {
                in_word = true;
                let mut closed = false;
                while let Some(inner) = chars.next() {
                    match inner {
                        '"' => {
                            closed = true;
                            break;
                        }
                        '\\' => {
                            let escaped = chars.next()?;
                            if matches!(escaped, '"' | '\\' | '$' | '`' | '\n') {
                                if escaped != '\n' {
                                    current.push(escaped);
                                }
                            } else {
                                current.push('\\');
                                current.push(escaped);
                            }
                        }
                        other => current.push(other),
                    }
                }
                if !closed {
                    return None;
                }
            }
            '\\' => {
                in_word = true;
                let escaped = chars.next()?;
                if escaped != '\n' {
                    current.push(escaped);
                }
            }
            other => {
                in_word = true;
                current.push(other);
            }
        }
    }

    if in_word {
        words.push(current);
    }
    Some(words)
}

/// Check whether `cmd` looks like a Siltbed `session-start` hook command for `client`.
pub fn is_siltbed_hook_command(cmd: &str, client: &str) -> bool {
    let Some(words) = split_shell_words(cmd) else {
        return false;
    };
    let Some(program) = words.first() else {
        return false;
    };
    if Path::new(program).file_name() != Some(OsStr::new("silt")) {
        return false;
    }
    if words.get(1).map(String::as_str) != Some("hook")
        || words.get(2).map(String::as_str) != Some("session-start")
    {
        return false;
    }
    let rest = words.get(3..).unwrap_or_default();
    rest.windows(2).any(|pair| {
        pair.first().map(String::as_str) == Some("--client")
            && pair.get(1).map(String::as_str) == Some(client)
    }) || rest
        .iter()
        .any(|arg| arg.strip_prefix("--client=") == Some(client))
}

/// Extract the program path (word 0) from a shell command string.
pub fn extract_shell_program(cmd: &str) -> Option<String> {
    split_shell_words(cmd)?.into_iter().next()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_paths_with_spaces_quotes_and_dollar() {
        assert_eq!(
            shell_quote("/Users/alice/.siltbed/bin/silt"),
            "/Users/alice/.siltbed/bin/silt"
        );
        assert_eq!(
            shell_quote("/tmp/a b/.siltbed/bin/silt"),
            "'/tmp/a b/.siltbed/bin/silt'"
        );
        assert_eq!(
            shell_quote("/tmp/a'b/.siltbed/bin/silt"),
            "'/tmp/a'\\''b/.siltbed/bin/silt'"
        );
        assert_eq!(
            shell_quote("/tmp/a\"b$HOME/.siltbed/bin/silt"),
            "'/tmp/a\"b$HOME/.siltbed/bin/silt'"
        );
    }

    #[test]
    fn roundtrips_quoted_hook_command_through_tokenizer() {
        let weird_path = "/tmp/dir with space & 'single' \"double\" $VAR/.siltbed/bin/silt";
        let cmd = format_hook_command(weird_path, "claude_code");
        let words = split_shell_words(&cmd).expect("valid shell command");
        assert_eq!(
            words,
            vec![
                weird_path,
                "hook",
                "session-start",
                "--client",
                "claude_code"
            ]
        );
        assert!(is_siltbed_hook_command(&cmd, "claude_code"));
        assert!(!is_siltbed_hook_command(&cmd, "codex"));
        assert_eq!(extract_shell_program(&cmd).as_deref(), Some(weird_path));
    }
}
