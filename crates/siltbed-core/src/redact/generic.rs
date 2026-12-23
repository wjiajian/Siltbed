//! Generic `key = value` Layer 1 secret scanner (§3.5).
//!
//! Covers single-syntax forms (including non-random passwords). Arbitrary combinations
//! of decorations around random-looking values are handled by Layer 2 (`proximity`).

use regex::{Regex, RegexBuilder};

use crate::lexical::is_cjk;
use crate::redact::primitives::{
    ByteMatch, SecretValueMode, count_backslashes_forward, ensure_progress, is_any_quote_char,
    is_digit_free_dotted_ident, is_exact_known_placeholder, is_exempt_fs_path,
    is_exempt_placeholder_value, is_fullwidth_or_cjk_punct, is_inline_ws,
    is_inside_known_placeholder_tag, is_placeholder_identifier, is_valid_code_path,
    match_known_placeholder_at, meets_secret_threshold, scan_quoted_value,
    scan_quoted_value_bounded, skip_inline_ws, skip_key_closing_syntax, try_parse_opening_quote,
};
use crate::redact::{RedactError, RedactKind};

const GENERIC_KEY_PATTERN: &str = r"(?i)[A-Za-z0-9_\-]{0,40}(?:password|passwd|pwd|secret[_\-. ]?key|client[_\-. ]?secret|api[_\-. ]?secret|api[_\-. ]?key|access[_\-. ]?key|private[_\-. ]?key|signing[_\-. ]?key|api[_\-. ]?token|auth[_\-. ]?token|access[_\-. ]?token|refresh[_\-. ]?token|secret|token|credential|bearer)[A-Za-z0-9_\-]{0,32}|密钥|密码|私钥|令牌|口令";

const EXCLUDED_KEY_SUFFIX_WORDS: &[&str] = &[
    "url", "uri", "file", "path", "dir", "count", "limit", "type", "name", "id", "env", "var",
    "expires", "ttl",
];

const ALLOWED_TYPE_ANNOTATIONS: &[&str] = &[
    "option<&'static str>",
    "option<string>",
    "option<&str>",
    "string | undefined",
    "string | null",
    "&'static str",
    "secretstring",
    "secretstr",
    "string?",
    "string",
    "secret",
    "&str",
    "str",
];

const MAX_PAREN_NOTE_CHARS: usize = 20;
const MAX_CLI_PREFIX_CHARS: usize = 40;
const LOOKAHEAD_LIMIT_BYTES: usize = 160;

pub(crate) struct CompiledGenericScanner {
    key_regex: Regex,
}

impl CompiledGenericScanner {
    pub(crate) fn compile(size_limit: usize, dfa_size_limit: usize) -> Result<Self, RedactError> {
        let key_regex = RegexBuilder::new(GENERIC_KEY_PATTERN)
            .size_limit(size_limit)
            .dfa_size_limit(dfa_size_limit)
            .build()
            .map_err(|_| RedactError::RuleCompileFailed {
                rule: "generic_secret_key",
            })?;
        Ok(Self { key_regex })
    }

    pub(crate) fn scan(&self, text: &str, out: &mut Vec<ByteMatch>) {
        let bytes = text.as_bytes();
        let mut cursor: usize = 0;
        let mut scratch = ScanScratch::default();

        while cursor < text.len() {
            let Some(m) = self.key_regex.find_at(text, cursor) else {
                break;
            };
            let (key_start, key_end, key_str) = (m.start(), m.end(), m.as_str());
            let is_zh = !key_str.is_ascii();

            if is_inside_known_placeholder_tag(text, key_start, key_end)
                || (!is_zh
                    && (key_start > 0
                        && bytes
                            .get(key_start - 1)
                            .is_some_and(u8::is_ascii_alphanumeric)
                        || has_excluded_key_suffix(key_str)))
            {
                cursor = ensure_progress(text, cursor, key_end);
                continue;
            }

            let is_cli = is_double_dash_cli_key(text, key_start, key_str);
            let (after_close, only_ws) = skip_key_trailing_syntax(text, key_end);
            let Some(val_pos) = match_generic_separator(text, after_close, is_cli && only_ws)
            else {
                cursor = ensure_progress(text, key_start, key_end);
                continue;
            };
            if val_pos >= text.len() {
                break;
            }

            let is_pw = is_password_class_key(key_str, is_zh);
            let val_mode = if is_pw {
                SecretValueMode::Base
            } else {
                SecretValueMode::NonPasswordGeneric
            };

            let next_cursor = if let Some(open) = try_parse_opening_quote(text, val_pos) {
                let (inner_s, val_e, after_q) = scan_quoted_value(text, open);
                emit_if_generic_secret(text, inner_s, val_e, val_mode, out);
                after_q
            } else {
                self.scan_unquoted_value(text, val_pos, is_pw, val_mode, &mut scratch, out)
            };
            cursor = ensure_progress(text, key_start, next_cursor);
        }
    }

    fn scan_unquoted_value(
        &self,
        text: &str,
        val_start: usize,
        is_pw: bool,
        val_mode: SecretValueMode,
        scratch: &mut ScanScratch,
        out: &mut Vec<ByteMatch>,
    ) -> usize {
        if text.get(val_start..val_start + 2) == Some("${") {
            return scan_brace_expansion_value(text, val_start, val_mode, out);
        }
        let arg_mode = if is_pw {
            SecretValueMode::RequireDigit
        } else {
            SecretValueMode::NonPasswordGeneric
        };
        if let Some(after) =
            try_scan_function_call(text, val_start, arg_mode, &mut scratch.paren_cache, out)
        {
            return after;
        }
        // Symmetric Markdown emphasis wrapping an unquoted value (`Password: **val**`).
        if let Some((marker, run)) = emphasis_prefix(text, val_start) {
            let inner_s = val_start + run;
            let (raw_e, next_cur) =
                self.find_unquoted_value_bounds(text, inner_s, &mut scratch.no_rparen_until);
            if raw_e >= inner_s + run
                && text
                    .get(raw_e - run..raw_e)
                    .is_some_and(|s| s.bytes().all(|b| b == marker))
            {
                emit_if_generic_secret(text, inner_s, raw_e - run, val_mode, out);
                return next_cur;
            }
        }
        let (val_end, next_cur) =
            self.find_unquoted_value_bounds(text, val_start, &mut scratch.no_rparen_until);
        emit_if_generic_secret(text, val_start, val_end, val_mode, out);
        next_cur
    }

    fn find_unquoted_value_bounds(
        &self,
        text: &str,
        val_start: usize,
        no_rparen_until: &mut usize,
    ) -> (usize, usize) {
        let mut pos = val_start;
        let mut stopped_for_next_key = false;

        while pos < text.len() {
            if let Some(after_ph) = match_known_placeholder_at(text, pos) {
                pos = after_ph;
                continue;
            }
            if pos == val_start
                && text.get(pos..pos + 2) == Some("$(")
                && pos + 2 >= *no_rparen_until
            {
                match text.get(pos + 2..).and_then(|s| s.find([')', '\r', '\n'])) {
                    Some(rel) if text.as_bytes().get(pos + 2 + rel) == Some(&b')') => {
                        pos = pos + 2 + rel + 1;
                        break;
                    }
                    Some(rel) => *no_rparen_until = pos + 2 + rel,
                    None => *no_rparen_until = text.len(),
                }
            }
            let Some(ch) = text.get(pos..).and_then(|s| s.chars().next()) else {
                break;
            };
            if ch.is_whitespace()
                || is_any_quote_char(ch)
                || is_cjk(ch)
                || is_fullwidth_or_cjk_punct(ch)
            {
                break;
            }
            if matches!(ch, ')' | ']' | '}')
                && text
                    .get(pos + 1..)
                    .and_then(|s| s.chars().next())
                    .is_none_or(|n| {
                        n.is_whitespace()
                            || is_any_quote_char(n)
                            || matches!(n, ',' | ';' | ')' | ']' | '}')
                    })
            {
                break;
            }
            if matches!(ch, ',' | ';') {
                let after = skip_inline_ws(text, pos + ch.len_utf8());
                if self.looks_like_key_plus_separator_at(text, after) {
                    stopped_for_next_key = true;
                    break;
                }
            }
            pos += ch.len_utf8();
        }

        let mut end = pos;
        while end > val_start && matches!(text.as_bytes().get(end - 1), Some(b',' | b';')) {
            end -= 1;
        }
        (end, if stopped_for_next_key { pos + 1 } else { pos })
    }

    fn looks_like_key_plus_separator_at(&self, text: &str, pos: usize) -> bool {
        let scan_pos = try_parse_opening_quote(text, pos).map_or(pos, |o| o.inner_start);
        let win_end = text.floor_char_boundary(
            scan_pos
                .saturating_add(LOOKAHEAD_LIMIT_BYTES)
                .min(text.len()),
        );
        let Some(m) = text
            .get(scan_pos..win_end)
            .and_then(|w| self.key_regex.find(w))
        else {
            return false;
        };
        if m.start() != 0 || (m.as_str().is_ascii() && has_excluded_key_suffix(m.as_str())) {
            return false;
        }
        let (after_close, _) = skip_key_trailing_syntax(text, scan_pos + m.end());
        match_generic_separator(text, after_close, false).is_some()
    }
}

fn emit_if_generic_secret(
    text: &str,
    start: usize,
    end: usize,
    mode: SecretValueMode,
    out: &mut Vec<ByteMatch>,
) {
    if end > start
        && let Some(val) = text.get(start..end)
        && !is_exact_known_placeholder(val)
        && !is_exempt_placeholder_value(val)
        && !is_digit_free_dotted_ident(val)
        && !is_exempt_fs_path(val)
        && meets_secret_threshold(val, mode)
    {
        out.push(ByteMatch {
            start,
            end,
            kind: RedactKind::GenericSecret,
        });
    }
}

fn is_double_dash_cli_key(text: &str, key_start: usize, key_str: &str) -> bool {
    if key_str.contains(' ') {
        return false;
    }
    if key_str.starts_with("--") && !key_str.starts_with("---") && key_str.len() > 2 {
        return true;
    }
    // §3.5 (补 2): Allow Chinese CLI flags with optional leading identifier before the Chinese
    // keyword (e.g. `--密码`, `--API密钥`, `--数据库密码`), bounded to 40 chars (matching
    // the ASCII key prefix cap `[A-Za-z0-9_\-]{0,40}`) so repeated Chinese keys stay O(N).
    let mut tok_start = key_start;
    let mut scanned_chars: usize = 0;
    if let Some(prefix) = text.get(..key_start) {
        for (idx, ch) in prefix.char_indices().rev() {
            if ch.is_alphanumeric() || matches!(ch, '_' | '-') {
                scanned_chars += 1;
                if scanned_chars > MAX_CLI_PREFIX_CHARS {
                    return false;
                }
                tok_start = idx;
            } else {
                break;
            }
        }
    }
    let Some(lead) = text.get(tok_start..key_start) else {
        return false;
    };
    lead.starts_with("--") && !lead.starts_with("---")
}

fn emphasis_prefix(text: &str, pos: usize) -> Option<(u8, usize)> {
    let bytes = text.as_bytes();
    let &first = bytes.get(pos)?;
    if first != b'*' && first != b'_' {
        return None;
    }
    let mut run = 0;
    while bytes.get(pos + run) == Some(&first) && run <= 4 {
        run += 1;
    }
    if (1..=3).contains(&run)
        && text
            .get(pos + run..)
            .and_then(|s| s.chars().next())
            .is_some_and(|c| !c.is_whitespace() && c != char::from(first))
    {
        Some((first, run))
    } else {
        None
    }
}

fn skip_emphasis_run(text: &str, pos: usize) -> usize {
    let bytes = text.as_bytes();
    let Some(&first) = bytes.get(pos) else {
        return pos;
    };
    if first != b'*' && first != b'_' {
        return pos;
    }
    let mut run = 0;
    while bytes.get(pos + run) == Some(&first) && run <= 4 {
        run += 1;
    }
    if (1..=3).contains(&run) {
        pos + run
    } else {
        pos
    }
}

fn skip_key_trailing_syntax(text: &str, key_end: usize) -> (usize, bool) {
    let mut pos = skip_inline_ws(
        text,
        skip_emphasis_run(text, skip_key_closing_syntax(text, key_end)),
    );
    if let Some(after_paren) = try_skip_parenthetical_note(text, pos) {
        pos = skip_inline_ws(
            text,
            skip_emphasis_run(text, skip_inline_ws(text, after_paren)),
        );
    }
    let only_ws = pos > key_end
        && text
            .get(key_end..pos)
            .is_some_and(|s| s.chars().all(is_inline_ws));
    (pos, only_ws)
}

fn try_skip_parenthetical_note(text: &str, pos: usize) -> Option<usize> {
    let open = text.get(pos..)?.chars().next()?;
    let close = match open {
        '(' => ')',
        '（' => '）',
        _ => return None,
    };
    let inner_start = pos + open.len_utf8();
    let mut inner_chars: usize = 0;
    for (rel, ch) in text.get(inner_start..)?.char_indices() {
        if matches!(ch, '\r' | '\n' | '(' | '（') {
            return None;
        }
        if ch == close {
            return Some(inner_start + rel + ch.len_utf8());
        }
        inner_chars += 1;
        if inner_chars > MAX_PAREN_NOTE_CHARS {
            return None;
        }
    }
    None
}

fn advance_after_sep(text: &str, after_sep: usize) -> usize {
    let mut pos = after_sep;
    let after_em = skip_emphasis_run(text, pos);
    if after_em > pos
        && text
            .get(after_em..)
            .and_then(|s| s.chars().next())
            .is_some_and(|c| is_inline_ws(c) || is_any_quote_char(c))
    {
        pos = after_em;
    }
    pos = skip_inline_ws(text, pos);
    if let Some((_, run)) = emphasis_prefix(text, pos)
        && try_parse_opening_quote(text, pos + run).is_some()
    {
        pos += run;
    }
    pos
}

fn match_generic_separator(text: &str, pos: usize, is_cli_flag: bool) -> Option<usize> {
    if matches!(text.get(pos..pos + 2), Some(":=" | "=>")) {
        return Some(advance_after_sep(text, pos + 2));
    }
    if let Some(ch) = text.get(pos..).and_then(|s| s.chars().next()) {
        if matches!(ch, ':' | '：') {
            let sep_end = pos + ch.len_utf8();
            if let Some(after_ty) =
                try_skip_typed_annotation_and_eq(text, skip_inline_ws(text, sep_end))
            {
                return Some(skip_inline_ws(text, after_ty));
            }
            return Some(advance_after_sep(text, sep_end));
        }
        if matches!(ch, '=' | '＝') {
            return Some(advance_after_sep(text, pos + ch.len_utf8()));
        }
    }
    if let Some(tail) = text.get(pos..) {
        let conn_len = if tail.starts_with("就是") {
            Some("就是".len())
        } else if tail.starts_with(['是', '为']) {
            tail.chars().next().map(char::len_utf8)
        } else {
            None
        };
        if let Some(clen) = conn_len {
            let after_conn = pos + clen;
            let after_ws = skip_inline_ws(text, after_conn);
            if let Some(c) = text.get(after_ws..).and_then(|s| s.chars().next())
                && matches!(c, ':' | '：')
            {
                return Some(advance_after_sep(text, after_ws + c.len_utf8()));
            }
            return Some(advance_after_sep(text, after_conn));
        }
    }
    if is_cli_flag
        && text
            .get(pos..)
            .and_then(|s| s.chars().next())
            .is_some_and(|c| !matches!(c, '\r' | '\n' | '-'))
    {
        return Some(pos);
    }
    None
}

fn try_skip_typed_annotation_and_eq(text: &str, pos: usize) -> Option<usize> {
    let tail = text.get(pos..)?;
    for &ty in ALLOWED_TYPE_ANNOTATIONS {
        if tail
            .get(..ty.len())
            .is_some_and(|p| p.eq_ignore_ascii_case(ty))
        {
            let after_ty = pos + ty.len();
            if !ty.ends_with(['>', '?'])
                && text
                    .as_bytes()
                    .get(after_ty)
                    .is_some_and(|&b| b.is_ascii_alphanumeric() || b == b'_')
            {
                continue;
            }
            let eq_pos = skip_inline_ws(text, after_ty);
            if text.as_bytes().get(eq_pos) == Some(&b'=')
                && text.as_bytes().get(eq_pos + 1) != Some(&b'=')
            {
                return Some(eq_pos + 1);
            }
        }
    }
    None
}

pub(crate) fn has_excluded_key_suffix(key: &str) -> bool {
    let Some(last) = key
        .rsplit(['_', '-', '.', '/', ' '])
        .find(|s| !s.is_empty())
    else {
        return false;
    };
    let word = extract_last_camel_word(last);
    EXCLUDED_KEY_SUFFIX_WORDS
        .iter()
        .any(|&ex| word.eq_ignore_ascii_case(ex))
}

fn extract_last_camel_word(seg: &str) -> &str {
    let bytes = seg.as_bytes();
    let mut i = bytes.len();
    if bytes.last().is_some_and(u8::is_ascii_lowercase) {
        while i > 0 && bytes.get(i - 1).is_some_and(u8::is_ascii_lowercase) {
            i -= 1;
        }
        if i > 0 && bytes.get(i - 1).is_some_and(u8::is_ascii_uppercase) {
            i -= 1;
        }
    } else if bytes.last().is_some_and(u8::is_ascii_uppercase) {
        while i > 0 && bytes.get(i - 1).is_some_and(u8::is_ascii_uppercase) {
            i -= 1;
        }
    } else {
        return seg;
    }
    seg.get(i..).unwrap_or(seg)
}

fn is_password_class_key(key: &str, is_zh: bool) -> bool {
    if is_zh {
        return matches!(key, "密码" | "口令");
    }
    let is_pw = |w: &str| {
        w.eq_ignore_ascii_case("password")
            || w.eq_ignore_ascii_case("passwd")
            || w.eq_ignore_ascii_case("pwd")
    };
    key.split(['_', '-', '.', ' '])
        .filter(|s| !s.is_empty())
        .any(|p| is_pw(p) || is_pw(extract_last_camel_word(p)))
}

fn scan_brace_expansion_value(
    text: &str,
    val_start: usize,
    val_mode: SecretValueMode,
    out: &mut Vec<ByteMatch>,
) -> usize {
    let mut end = val_start + 2;
    let mut closed = false;
    if let Some(tail) = text.get(end..) {
        for (rel, ch) in tail.char_indices() {
            let abs = val_start + 2 + rel;
            if ch == '}' {
                end = abs + 1;
                closed = true;
                break;
            }
            if ch.is_whitespace() {
                end = abs;
                break;
            }
            end = abs + ch.len_utf8();
        }
    }
    if text
        .get(val_start..end)
        .is_some_and(is_exempt_placeholder_value)
    {
        return end;
    }
    if closed
        && let Some(inner) = text.get(val_start + 2..end - 1)
        && let Some(op_idx) = inner.find([':', '-', '=', '+', '?'])
        && inner.get(..op_idx).is_some_and(is_placeholder_identifier)
    {
        let op_len = usize::from(
            inner.as_bytes().get(op_idx) == Some(&b':')
                && inner
                    .as_bytes()
                    .get(op_idx + 1)
                    .is_some_and(|&b| matches!(b, b'-' | b'=' | b'+' | b'?')),
        ) + 1;
        emit_if_generic_secret(
            text,
            val_start + 2 + op_idx + op_len,
            end - 1,
            val_mode,
            out,
        );
        return end;
    }
    emit_if_generic_secret(text, val_start, end, val_mode, out);
    end
}

#[derive(Default)]
struct ScanScratch {
    paren_cache: LineParenCache,
    no_rparen_until: usize,
}

#[derive(Default)]
struct LineParenCache {
    line_start: usize,
    line_end: usize,
    pairs: Vec<(usize, usize)>,
}

impl LineParenCache {
    fn matching_close(&mut self, text: &str, open_paren: usize) -> Option<usize> {
        if !(self.line_start <= open_paren && open_paren < self.line_end) {
            self.rebuild_for_line(text, open_paren);
        }
        self.pairs
            .binary_search_by_key(&open_paren, |&(o, _)| o)
            .ok()
            .and_then(|idx| self.pairs.get(idx).map(|&(_, close)| close))
    }

    fn rebuild_for_line(&mut self, text: &str, pos: usize) {
        let bytes = text.as_bytes();
        let mut start = pos;
        while start > 0 && !matches!(bytes.get(start - 1), Some(b'\n' | b'\r')) {
            start -= 1;
        }
        let mut end = pos;
        while end < bytes.len() && !matches!(bytes.get(end), Some(b'\n' | b'\r')) {
            end += 1;
        }
        (self.line_start, self.line_end) = (start, end);
        self.pairs.clear();

        let mut stack: Vec<usize> = Vec::new();
        let mut i = start;
        while i < end {
            if let Some(open) = try_parse_opening_quote(text, i)
                && open.inner_start <= end
            {
                let (_, _, next_pos) = scan_quoted_value_bounded(text, open, end);
                i = ensure_progress(text, i, next_pos).min(end);
                continue;
            }
            match bytes.get(i) {
                Some(&b'(') => stack.push(i),
                Some(&b')') => {
                    if let Some(open_pos) = stack.pop() {
                        self.pairs.push((open_pos, i));
                    }
                }
                _ => {}
            }
            // Consume a whole backslash run at once: no position inside it can open a quote
            // that its start could not, and recounting per byte is quadratic (M1-195).
            let run = count_backslashes_forward(bytes, i).max(1);
            i = ensure_progress(text, i, i + run).min(end);
        }
        self.pairs.sort_unstable_by_key(|&(o, _)| o);
    }
}

fn try_scan_function_call(
    text: &str,
    val_start: usize,
    arg_mode: SecretValueMode,
    paren_cache: &mut LineParenCache,
    out: &mut Vec<ByteMatch>,
) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut p = val_start;
    while bytes
        .get(p)
        .is_some_and(|&b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':'))
    {
        p += 1;
    }
    if p == val_start
        || bytes.get(p) != Some(&b'(')
        || !text.get(val_start..p).is_some_and(is_valid_code_path)
    {
        return None;
    }

    let close_paren = paren_cache.matching_close(text, p)?;
    let (mut depth, mut seg_start, mut i) = (0usize, p + 1, p + 1);
    while i < close_paren {
        if let Some(open) = try_parse_opening_quote(text, i)
            && open.inner_start <= close_paren
        {
            let (_, _, next_pos) = scan_quoted_value_bounded(text, open, close_paren);
            i = ensure_progress(text, i, next_pos).min(close_paren);
            continue;
        }
        match bytes.get(i) {
            Some(b'(' | b'[' | b'{') => depth += 1,
            Some(b')' | b']' | b'}') => depth = depth.saturating_sub(1),
            Some(b',') if depth == 0 => {
                inspect_function_arg(text, seg_start, i, arg_mode, out);
                seg_start = i + 1;
            }
            _ => {}
        }
        let run = count_backslashes_forward(bytes, i).max(1); // M1-195
        i = ensure_progress(text, i, i + run).min(close_paren);
    }
    if seg_start < close_paren {
        inspect_function_arg(text, seg_start, close_paren, arg_mode, out);
    }
    Some(close_paren + 1)
}

fn inspect_function_arg(
    text: &str,
    a_start: usize,
    a_end: usize,
    arg_mode: SecretValueMode,
    out: &mut Vec<ByteMatch>,
) {
    let mut s = skip_inline_ws(text, a_start).min(a_end);
    let mut e = text
        .get(s..a_end)
        .map_or(a_end, |t| s + t.trim_end_matches(is_inline_ws).len());
    if let Some(open) = try_parse_opening_quote(text, s)
        && open.inner_start <= e
    {
        let (inner_s, inner_e, after_q) = scan_quoted_value_bounded(text, open, e);
        if after_q <= e {
            (s, e) = (inner_s, inner_e);
        }
    }
    emit_if_generic_secret(text, s, e, arg_mode, out);
}
