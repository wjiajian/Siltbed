//! Strictly $O(N)$ POSIX shell-aware `curl -u` / `--user` / `--proxy-user` / `-U`
//! credential scanner with line continuations and combined short flags (§3.5, M1-83, M1-89, M1-113).

use regex::{Regex, RegexBuilder};

use crate::redact::primitives::{
    ByteMatch, SecretValueMode, advance_one_char, ensure_progress, is_exact_known_placeholder,
    is_exempt_placeholder_value, is_inline_ws, meets_secret_threshold, skip_inline_ws,
};
use crate::redact::{RedactError, RedactKind};

const CURL_CMD_PATTERN: &str = r"(?i)curl";

pub(crate) struct CompiledCurlScanner {
    curl_cmd: Regex,
}

impl CompiledCurlScanner {
    pub(crate) fn compile(size_limit: usize, dfa_size_limit: usize) -> Result<Self, RedactError> {
        let curl_cmd = RegexBuilder::new(CURL_CMD_PATTERN)
            .size_limit(size_limit)
            .dfa_size_limit(dfa_size_limit)
            .build()
            .map_err(|_| RedactError::RuleCompileFailed { rule: "curl_cmd" })?;
        Ok(Self { curl_cmd })
    }

    pub(crate) fn scan(&self, text: &str, out: &mut Vec<ByteMatch>) {
        let bytes = text.as_bytes();
        let mut cursor: usize = 0;

        while cursor < text.len() {
            let Some(m) = self.curl_cmd.find_at(text, cursor) else {
                break;
            };
            let cmd_start = m.start();
            let cmd_end = m.end();

            let left_ok = cmd_start == 0
                || bytes
                    .get(cmd_start - 1)
                    .is_some_and(|&b| !b.is_ascii_alphanumeric() && b != b'_' && b != b'-');
            // M1-148: Support backslash-newline line continuation directly after `curl`.
            let after_sep = if let Some(after_cont) = skip_line_continuation(text, cmd_end) {
                skip_inline_ws(text, after_cont)
            } else {
                skip_inline_ws(text, cmd_end)
            };
            if !left_ok || after_sep == cmd_end {
                cursor = ensure_progress(text, cursor, cmd_end);
                continue;
            }

            let next_pos = scan_curl_args_on_line(text, after_sep, out);
            cursor = ensure_progress(text, cmd_start, next_pos);
        }
    }
}

struct ShellWord {
    raw_start: usize,
    raw_end: usize,
    logical: String,
    /// If the entire word was a single matching `'...'` or `"..."` quote pair, holds `(inner_start, inner_end)`.
    single_outer_quote: Option<(usize, usize)>,
}

fn skip_line_continuation(text: &str, pos: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    if bytes.get(pos) != Some(&b'\\') {
        return None;
    }
    match (bytes.get(pos + 1), bytes.get(pos + 2)) {
        (Some(b'\n'), _) => Some(pos + 2),
        (Some(b'\r'), Some(b'\n')) => Some(pos + 3),
        _ => None,
    }
}

/// Known `curl` no-argument boolean short flags that may precede `u`/`U` in a combined
/// short option cluster (e.g. `-su`, `-sSu`, `-fSLu`, `-kU`, M1-113).
const fn is_curl_bool_short_flag(b: u8) -> bool {
    matches!(
        b,
        b'a' | b'f'
            | b'g'
            | b'i'
            | b'j'
            | b'k'
            | b'l'
            | b'n'
            | b'p'
            | b'q'
            | b's'
            | b'v'
            | b'B'
            | b'G'
            | b'I'
            | b'J'
            | b'L'
            | b'M'
            | b'N'
            | b'O'
            | b'R'
            | b'S'
            | b'V'
            | b'Z'
            | b'0'
            | b'1'
            | b'2'
            | b'3'
            | b'4'
            | b'6'
            | b'#'
            | b':'
    )
}

enum ShortUserFlag<'a> {
    ExpectNextArg,
    Attached {
        prefix_len: usize,
        logical_rhs: &'a str,
    },
}

fn parse_curl_short_user_flag(logical: &str) -> Option<ShortUserFlag<'_>> {
    if !logical.starts_with('-') || logical.starts_with("--") || logical.len() < 2 {
        return None;
    }
    let bytes = logical.as_bytes();
    let mut i = 1;
    while let Some(&b) = bytes.get(i) {
        if b == b'u' || b == b'U' {
            let prefix_len = i + 1;
            if prefix_len == bytes.len() {
                return Some(ShortUserFlag::ExpectNextArg);
            }
            let logical_rhs = logical.get(prefix_len..)?;
            return Some(ShortUserFlag::Attached {
                prefix_len,
                logical_rhs,
            });
        }
        if is_curl_bool_short_flag(b) {
            i += 1;
        } else {
            return None;
        }
    }
    None
}

fn scan_curl_args_on_line(text: &str, mut pos: usize, out: &mut Vec<ByteMatch>) -> usize {
    let mut expect_user_arg = false;

    while pos < text.len() {
        let iter_start = pos;
        pos = skip_inline_ws(text, pos);
        if pos >= text.len() {
            break;
        }
        // M1-113: POSIX shell backslash-newline line continuation keeps command & flag state alive.
        if let Some(after_cont) = skip_line_continuation(text, pos) {
            pos = ensure_progress(text, iter_start, after_cont);
            continue;
        }
        let Some(ch) = text.get(pos..).and_then(|s| s.chars().next()) else {
            break;
        };
        if matches!(ch, '\r' | '\n' | ';' | '|' | '&') {
            return pos + ch.len_utf8();
        }

        let word = read_shell_word(text, pos);
        if word.raw_end <= pos {
            // Defensive progress guarantee (M1-89): never stall on any character.
            pos = advance_one_char(text, iter_start);
            break;
        }
        pos = ensure_progress(text, iter_start, word.raw_end);

        if expect_user_arg {
            expect_user_arg = false;
            emit_curl_credential_if_secret(
                word.raw_start,
                word.raw_end,
                word.single_outer_quote,
                &word.logical,
                out,
            );
            continue;
        }

        if matches!(word.logical.as_str(), "--user" | "--proxy-user") {
            expect_user_arg = true;
            continue;
        }

        if let Some(logical_rhs) = word
            .logical
            .strip_prefix("--user=")
            .or_else(|| word.logical.strip_prefix("--proxy-user="))
        {
            if let Some(raw_word) = text.get(word.raw_start..word.raw_end)
                && let Some(eq_rel) = raw_word.find('=')
            {
                let rhs_start = word.raw_start + eq_rel + 1;
                let rhs_end = word.raw_end;
                let inner = unwrap_matching_ascii_quote(text, rhs_start, rhs_end);
                emit_curl_credential_if_secret(rhs_start, rhs_end, inner, logical_rhs, out);
            }
            continue;
        }

        match parse_curl_short_user_flag(&word.logical) {
            Some(ShortUserFlag::ExpectNextArg) => {
                expect_user_arg = true;
            }
            Some(ShortUserFlag::Attached {
                prefix_len,
                logical_rhs,
            }) => {
                let raw_word = text.get(word.raw_start..word.raw_end).unwrap_or("");
                let expected_prefix = word.logical.get(..prefix_len).unwrap_or("");
                let rhs_start = if raw_word.starts_with(expected_prefix) {
                    word.raw_start + prefix_len
                } else {
                    word.raw_start
                };
                let rhs_end = word.raw_end;
                let inner = unwrap_matching_ascii_quote(text, rhs_start, rhs_end);
                emit_curl_credential_if_secret(rhs_start, rhs_end, inner, logical_rhs, out);
            }
            None => {}
        }
    }
    pos
}

/// Read one POSIX shell word with concatenation of adjacent unquoted, `'...'`, `"..."`,
/// and `\ `-escaped pieces (M1-83). Always stops on unescaped inline Unicode whitespace
/// (including `\u{000C}`, M1-89), newlines, or command separators `;`, `|`, `&`.
fn read_shell_word(text: &str, start: usize) -> ShellWord {
    let mut pos = start;
    let mut logical = String::new();
    let mut segment_count: usize = 0;
    let mut first_quote_inner: Option<(usize, usize)> = None;

    while pos < text.len() {
        let Some(ch) = text.get(pos..).and_then(|s| s.chars().next()) else {
            break;
        };
        if ch == '\r' || ch == '\n' || is_inline_ws(ch) || matches!(ch, ';' | '|' | '&') {
            break;
        }

        segment_count += 1;

        if ch == '\'' {
            let inner_start = pos + 1;
            let (inner_end, next_pos, closed) = scan_single_quoted_piece(text, inner_start);
            if let Some(piece) = text.get(inner_start..inner_end) {
                logical.push_str(piece);
            }
            if segment_count == 1 && closed {
                first_quote_inner = Some((inner_start, inner_end));
            }
            pos = ensure_progress(text, pos, next_pos);
        } else if ch == '"' {
            let inner_start = pos + 1;
            let (inner_end, next_pos, closed) =
                scan_double_quoted_piece(text, inner_start, &mut logical);
            if segment_count == 1 && closed {
                first_quote_inner = Some((inner_start, inner_end));
            }
            pos = ensure_progress(text, pos, next_pos);
        } else {
            let next_pos = scan_unquoted_piece(text, pos, &mut logical);
            pos = ensure_progress(text, pos, next_pos);
        }
    }

    let single_outer_quote = if segment_count == 1 {
        first_quote_inner
    } else {
        None
    };

    ShellWord {
        raw_start: start,
        raw_end: pos,
        logical,
        single_outer_quote,
    }
}

/// M1-148: POSIX shell single-quoted strings may span lines until the matching `'`.
/// If no closing `'` exists anywhere in the remainder of `text`, falls back to EOL.
fn scan_single_quoted_piece(text: &str, inner_start: usize) -> (usize, usize, bool) {
    if let Some(tail) = text.get(inner_start..) {
        if let Some(rel) = tail.find('\'') {
            let abs = inner_start + rel;
            return (abs, abs + 1, true);
        }
        if let Some(eol) = tail.find(['\r', '\n']) {
            let abs = inner_start + eol;
            return (abs, abs, false);
        }
    }
    (text.len(), text.len(), false)
}

/// M1-168: POSIX shell double-quoted strings may span lines until the matching unescaped `"`
/// (falling back to the first EOL if unclosed), and backslash inside `"..."` ONLY escapes
/// `$`, `` ` ``, `"`, `\`, and line continuation (`\n` / `\r\n`).
fn scan_double_quoted_piece(
    text: &str,
    inner_start: usize,
    logical: &mut String,
) -> (usize, usize, bool) {
    let mut pos = inner_start;
    let mut first_eol: Option<(usize, usize)> = None;
    while let Some(ch) = text.get(pos..).and_then(|s| s.chars().next()) {
        if ch == '"' {
            return (pos, pos + 1, true);
        }
        if matches!(ch, '\r' | '\n') && first_eol.is_none() {
            first_eol = Some((pos, logical.len()));
        }
        if ch == '\\' {
            if let Some(after_cont) = skip_line_continuation(text, pos) {
                pos = after_cont;
                continue;
            }
            if let Some(next_ch) = text.get(pos + 1..).and_then(|s| s.chars().next())
                && matches!(next_ch, '$' | '`' | '"' | '\\')
            {
                logical.push(next_ch);
                pos += 2;
                continue;
            }
        }
        logical.push(ch);
        pos += ch.len_utf8();
    }
    if let Some((eol_pos, logical_len)) = first_eol {
        logical.truncate(logical_len);
        (eol_pos, eol_pos, false)
    } else {
        (text.len(), text.len(), false)
    }
}

fn scan_unquoted_piece(text: &str, start: usize, logical: &mut String) -> usize {
    let mut pos = start;
    while let Some(ch) = text.get(pos..).and_then(|s| s.chars().next()) {
        if ch == '\r'
            || ch == '\n'
            || is_inline_ws(ch)
            || matches!(ch, ';' | '|' | '&' | '\'' | '"')
        {
            break;
        }
        if ch == '\\' {
            if let Some(after_cont) = skip_line_continuation(text, pos) {
                pos = after_cont;
                continue;
            }
            if let Some(next_ch) = text.get(pos + 1..).and_then(|s| s.chars().next())
                && !matches!(next_ch, '\r' | '\n')
            {
                logical.push(next_ch);
                pos += 1 + next_ch.len_utf8();
                continue;
            }
        }
        logical.push(ch);
        pos += ch.len_utf8();
    }
    pos
}

fn unwrap_matching_ascii_quote(text: &str, start: usize, end: usize) -> Option<(usize, usize)> {
    let slice = text.get(start..end)?;
    if slice.len() >= 2
        && ((slice.starts_with('"') && slice.ends_with('"'))
            || (slice.starts_with('\'') && slice.ends_with('\'')))
    {
        Some((start + 1, end - 1))
    } else {
        None
    }
}

fn emit_curl_credential_if_secret(
    raw_start: usize,
    raw_end: usize,
    inner_quote: Option<(usize, usize)>,
    logical: &str,
    out: &mut Vec<ByteMatch>,
) {
    if raw_start >= raw_end || is_exact_known_placeholder(logical) {
        return;
    }
    let Some((user, pass)) = logical.split_once(':') else {
        return;
    };
    if !pass.is_empty()
        && is_exempt_placeholder_value(pass)
        && !meets_secret_threshold(user, SecretValueMode::Base)
    {
        return;
    }
    let (start, end) = inner_quote.unwrap_or((raw_start, raw_end));
    if start < end {
        out.push(ByteMatch {
            start,
            end,
            kind: RedactKind::AuthHeader,
        });
    }
}
