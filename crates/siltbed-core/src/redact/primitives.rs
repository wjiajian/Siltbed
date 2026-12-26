//! Shared linear-time scanning, whitespace, quoting, placeholder, and entropy
//! primitives used by every redaction module (§3.5).
//!
//! Invariant: every scanner loop MUST advance by at least one UTF-8 character
//! (via `advance_one_char`) or terminate, guaranteeing zero infinite loops (M1-89).

use crate::lexical::is_cjk;
use crate::redact::RedactKind;

/// Maximum byte length of any known `RedactKind::as_str()` label (e.g. `pem_private_key` = 15).
const MAX_PLACEHOLDER_KIND_BYTES: usize = 24;

/// A single raw byte-offset match produced by a scanner on the current round's text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ByteMatch {
    pub start: usize,
    pub end: usize,
    pub kind: RedactKind,
}

/// Threshold mode for secret-value qualification per revised §3.5 (M1-101, M1-117).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SecretValueMode {
    /// Base §3.5 threshold: len >= 12, distinct >= 6, entropy >= 3.0.
    Base,
    /// Base threshold + at least one ASCII digit.
    RequireDigit,
    /// Non-password generic key (§3.5, M1-117): base threshold + BOTH an ASCII letter AND
    /// an ASCII digit + NOT a `SCREAMING_SNAKE_CASE` identifier (`ANTHROPIC_API_KEY_2`).
    NonPasswordGeneric,
}

/// Supported quoting delimiters per §3.5 (ASCII + Chinese paired quotes, M1-81).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum QuoteDelim {
    AsciiDouble,
    AsciiSingle,
    AsciiBacktick,
    ChineseDouble,      // “ ... ”
    ChineseSingle,      // ‘ ... ’
    ChineseCorner,      // 「 ... 」
    ChineseWhiteCorner, // 『 ... 』
}

impl QuoteDelim {
    pub(crate) const fn closing_char(self) -> char {
        match self {
            Self::AsciiDouble => '"',
            Self::AsciiSingle => '\'',
            Self::AsciiBacktick => '`',
            Self::ChineseDouble => '”',
            Self::ChineseSingle => '’',
            Self::ChineseCorner => '」',
            Self::ChineseWhiteCorner => '』',
        }
    }

    pub(crate) const fn is_ascii(self) -> bool {
        matches!(
            self,
            Self::AsciiDouble | Self::AsciiSingle | Self::AsciiBacktick
        )
    }

    pub(crate) const fn from_open_char(ch: char) -> Option<Self> {
        match ch {
            '"' => Some(Self::AsciiDouble),
            '\'' => Some(Self::AsciiSingle),
            '`' => Some(Self::AsciiBacktick),
            '“' => Some(Self::ChineseDouble),
            '‘' => Some(Self::ChineseSingle),
            '「' => Some(Self::ChineseCorner),
            '『' => Some(Self::ChineseWhiteCorner),
            _ => None,
        }
    }
}

/// Parsed opening quote metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OpeningQuote {
    pub inner_start: usize,
    pub delim: QuoteDelim,
    pub open_bs: usize,
}

/// Advance strictly by one Unicode scalar value from `pos` (clamped at `text.len()`).
pub(crate) fn advance_one_char(text: &str, pos: usize) -> usize {
    if pos >= text.len() {
        return text.len();
    }
    text.ceil_char_boundary(pos.saturating_add(1).min(text.len()))
}

/// Guarantee strict forward progress for a scanner cursor (`next > cur`, or `text.len()`).
pub(crate) fn ensure_progress(text: &str, cur: usize, proposed: usize) -> usize {
    if proposed > cur {
        proposed.min(text.len())
    } else {
        advance_one_char(text, cur)
    }
}

/// Returns `true` for any Unicode whitespace other than line breaks (`\n`, `\r`).
///
/// Covers ASCII space, `\t`, form feed `\u{000C}`, vertical tab `\u{000B}`,
/// NBSP `\u{00A0}`, and fullwidth space `\u{3000}` (§3.5, M1-81, M1-89).
pub(crate) fn is_inline_ws(ch: char) -> bool {
    ch.is_whitespace() && !matches!(ch, '\n' | '\r')
}

/// Skip unlimited inline (non-newline) Unicode whitespace starting at `pos`.
pub(crate) fn skip_inline_ws(text: &str, mut pos: usize) -> usize {
    if let Some(tail) = text.get(pos..) {
        for ch in tail.chars() {
            if is_inline_ws(ch) {
                pos += ch.len_utf8();
            } else {
                break;
            }
        }
    }
    pos
}

/// Count consecutive ASCII `\` bytes starting at `pos`.
pub(crate) fn count_backslashes_forward(bytes: &[u8], pos: usize) -> usize {
    let mut n = 0;
    while bytes.get(pos + n) == Some(&b'\\') {
        n += 1;
    }
    n
}

/// Count consecutive ASCII `\` bytes immediately preceding `pos` (not before `floor`).
pub(crate) fn count_backslashes_before(bytes: &[u8], floor: usize, pos: usize) -> usize {
    let mut n = 0;
    while pos > floor + n && bytes.get(pos - 1 - n) == Some(&b'\\') {
        n += 1;
    }
    n
}

/// If `pos` sits at a Python string prefix (`f`, `r`, `b`, `u`, `fr`, `rf`, `br`, `rb`,
/// case-insensitive) immediately followed by optional `\` escapes and an ASCII `"` or `'`,
/// return the byte position right after the prefix; otherwise return `pos`.
pub(crate) fn skip_python_string_prefix(bytes: &[u8], pos: usize) -> usize {
    let b0 = bytes.get(pos).copied().map(|b| b.to_ascii_lowercase());
    let b1 = bytes.get(pos + 1).copied().map(|b| b.to_ascii_lowercase());
    let pref_len = match (b0, b1) {
        (Some(b'f' | b'b'), Some(b'r')) | (Some(b'r'), Some(b'f' | b'b')) => 2,
        (Some(b'f' | b'r' | b'b' | b'u'), _) => 1,
        _ => return pos,
    };
    let after_pref = pos + pref_len;
    let bs = count_backslashes_forward(bytes, after_pref);
    if bytes
        .get(after_pref + bs)
        .is_some_and(|&b| matches!(b, b'"' | b'\''))
    {
        after_pref
    } else {
        pos
    }
}

/// Try parsing an opening quote at `pos` (optional Python prefix for ASCII `"`/`'`,
/// optional backslash escapes, then ASCII or Chinese opening quote).
pub(crate) fn try_parse_opening_quote(text: &str, pos: usize) -> Option<OpeningQuote> {
    let bytes = text.as_bytes();
    let q_pos = skip_python_string_prefix(bytes, pos);
    let open_bs = count_backslashes_forward(bytes, q_pos);
    let quote_start = q_pos + open_bs;
    let ch = text.get(quote_start..)?.chars().next()?;
    let delim = QuoteDelim::from_open_char(ch)?;
    // Python string prefix only applies to ASCII `"` or `'`.
    if q_pos != pos && !matches!(delim, QuoteDelim::AsciiDouble | QuoteDelim::AsciiSingle) {
        return None;
    }
    Some(OpeningQuote {
        inner_start: quote_start + ch.len_utf8(),
        delim,
        open_bs,
    })
}

/// Scan a quoted value starting from `open.inner_start` up to `limit` per §3.5:
/// - Closes at the matching quote whose preceding backslash depth `<= open.open_bs`
///   (or even backslash count when `open.open_bs == 0` for ASCII quotes).
/// - Unclosed quote takes everything through end of line (`\r` / `\n`) or `limit`.
///
/// Returns `(inner_start, val_end, next_cursor)`.
pub(crate) fn scan_quoted_value_bounded(
    text: &str,
    open: OpeningQuote,
    limit: usize,
) -> (usize, usize, usize) {
    let bytes = text.as_bytes();
    let close_ch = open.delim.closing_char();
    let bound = limit.min(text.len());
    let inner_start = open.inner_start.min(bound);

    if let Some(tail) = text.get(inner_start..bound) {
        for (rel, ch) in tail.char_indices() {
            let abs = inner_start + rel;
            if ch == '\r' || ch == '\n' {
                return (inner_start, abs, abs);
            }
            if ch == close_ch {
                let bs_before = count_backslashes_before(bytes, inner_start, abs);
                if bs_before <= open.open_bs {
                    let val_end = abs - bs_before;
                    return (inner_start, val_end, abs + ch.len_utf8());
                }
                if open.open_bs == 0 && open.delim.is_ascii() && bs_before.is_multiple_of(2) {
                    return (inner_start, abs, abs + ch.len_utf8());
                }
            }
        }
    }
    (inner_start, bound, bound)
}

/// Scan a quoted value starting from `open.inner_start` through end of line / EOF.
pub(crate) fn scan_quoted_value(text: &str, open: OpeningQuote) -> (usize, usize, usize) {
    scan_quoted_value_bounded(text, open, text.len())
}

/// Skip optional closing quote (ASCII or Chinese, possibly backslash-escaped),
/// inline whitespace, and optional `]` after a key name (e.g. `headers["Authorization"]`,
/// `\"password\"`, `"密码"`, `「密码」`).
pub(crate) fn skip_key_closing_syntax(text: &str, mut pos: usize) -> usize {
    let bytes = text.as_bytes();
    let bs = count_backslashes_forward(bytes, pos);
    if let Some(ch) = text.get(pos + bs..).and_then(|s| s.chars().next())
        && matches!(ch, '"' | '\'' | '`' | '”' | '’' | '」' | '』')
    {
        pos += bs + ch.len_utf8();
    }
    pos = skip_inline_ws(text, pos);
    if bytes.get(pos) == Some(&b']') {
        pos += 1;
        pos = skip_inline_ws(text, pos);
    }
    pos
}

/// Returns `true` for CJK/fullwidth punctuation that terminates unquoted values.
pub(crate) const fn is_fullwidth_or_cjk_punct(ch: char) -> bool {
    matches!(
        ch,
        '\u{3000}'..='\u{303F}'
            | '\u{FF01}'..='\u{FF60}'
            | '\u{FFE0}'..='\u{FFEE}'
            | '\u{2018}'..='\u{201F}'
    )
}

/// Returns `true` if `ch` is any ASCII or Chinese quotation character.
pub(crate) const fn is_any_quote_char(ch: char) -> bool {
    matches!(
        ch,
        '"' | '\'' | '`' | '“' | '”' | '‘' | '’' | '「' | '」' | '『' | '』'
    )
}

/// Returns `true` iff `s` is literally `[REDACTED:<known_kind>]` produced by this redactor.
pub fn is_exact_known_placeholder(s: &str) -> bool {
    let Some(rest) = s.strip_prefix("[REDACTED:") else {
        return false;
    };
    let Some(kind_str) = rest.strip_suffix(']') else {
        return false;
    };
    RedactKind::ALL.iter().any(|k| k.as_str() == kind_str)
}

/// Returns `true` if `text[start..end]` falls anywhere inside an exact
/// `[REDACTED:<known_kind>]` placeholder produced by this redactor (bounded O(1) check).
pub(crate) fn is_inside_known_placeholder_tag(text: &str, start: usize, end: usize) -> bool {
    const PREFIX: &str = "[REDACTED:";
    let search_lo = text.ceil_char_boundary(
        start
            .saturating_sub(PREFIX.len() + MAX_PLACEHOLDER_KIND_BYTES)
            .min(text.len()),
    );
    let Some(window) = text.get(search_lo..start.min(text.len())) else {
        return false;
    };
    let Some(rel) = window.rfind(PREFIX) else {
        return false;
    };
    let ph_start = search_lo + rel;
    match_known_placeholder_at(text, ph_start).is_some_and(|ph_end| end <= ph_end)
}

/// If `text[pos..]` begins with an exact `[REDACTED:<known_kind>]` placeholder,
/// return the byte offset immediately after its closing `]`.
pub(crate) fn match_known_placeholder_at(text: &str, pos: usize) -> Option<usize> {
    const PREFIX: &str = "[REDACTED:";
    if !text.get(pos..)?.starts_with(PREFIX) {
        return None;
    }
    let search_end = pos
        .saturating_add(PREFIX.len() + MAX_PLACEHOLDER_KIND_BYTES + 2)
        .min(text.len());
    let win = text.as_bytes().get(pos + PREFIX.len()..search_end)?;
    let close_rel = win.iter().position(|&b| b == b']')?;
    let end = pos + PREFIX.len() + close_rel + 1;
    let candidate = text.get(pos..end)?;
    if is_exact_known_placeholder(candidate) {
        Some(end)
    } else {
        None
    }
}

/// Strictly $O(N)$ linear stripper removing exact `[REDACTED:<known_kind>]` placeholders.
///
/// Inspects at most `MAX_PLACEHOLDER_KIND_BYTES` after each `[REDACTED:` prefix so
/// adversarial strings of unclosed `[REDACTED:` prefixes never become quadratic (M1-90).
pub(crate) fn strip_known_placeholders_linear(s: &str) -> String {
    const PREFIX: &str = "[REDACTED:";
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut cursor: usize = 0;

    while let Some(tail) = s.get(cursor..) {
        let Some(rel) = tail.find(PREFIX) else {
            out.push_str(tail);
            break;
        };
        if let Some(before) = tail.get(..rel) {
            out.push_str(before);
        }
        let abs_start = cursor + rel;
        let after_prefix = abs_start + PREFIX.len();
        let search_limit = after_prefix
            .saturating_add(MAX_PLACEHOLDER_KIND_BYTES + 1)
            .min(bytes.len());
        let found_close = bytes
            .get(after_prefix..search_limit)
            .and_then(|win| win.iter().position(|&b| b == b']'));

        if let Some(close_rel) = found_close
            && let Some(candidate) = s.get(abs_start..=after_prefix + close_rel)
            && is_exact_known_placeholder(candidate)
        {
            cursor = after_prefix + close_rel + 1;
            continue;
        }
        // Not a known placeholder (e.g. unclosed `[REDACTED:` or `[REDACTED:fake]`): keep literal.
        out.push_str(PREFIX);
        cursor = after_prefix;
    }
    out
}

/// Pure §3.5 threshold check without placeholder-value exemptions (for Layer 2 proximity):
/// `chars().count() >= 12`, `distinct_bytes >= 6`, UTF-8 byte Shannon entropy `>= 3.0`.
pub(crate) fn meets_pure_threshold(val: &str) -> bool {
    if val.chars().count() < 12 {
        return false;
    }
    let (distinct, entropy) = byte_diversity_and_entropy(val.as_bytes());
    distinct >= 6 && entropy >= 3.0
}

/// Strip exact known placeholders AND CJK characters in strictly $O(N)$ time, then check
/// whether the residual satisfies §3.5's threshold:
/// - `chars().count() >= 12`
/// - `distinct_bytes >= 6`
/// - UTF-8 byte Shannon entropy `>= 3.0`
/// - Additional constraints per `mode` (`RequireDigit` or `NonPasswordGeneric`, §3.5 / M1-117).
pub(crate) fn meets_secret_threshold(val: &str, mode: SecretValueMode) -> bool {
    let no_ph = strip_known_placeholders_linear(val);
    let residual: String = no_ph.chars().filter(|&ch| !is_cjk(ch)).collect();
    if residual.chars().count() < 12 {
        return false;
    }
    if is_exempt_placeholder_value(&residual) {
        return false;
    }
    match mode {
        SecretValueMode::Base => {}
        SecretValueMode::RequireDigit => {
            if !residual.bytes().any(|b| b.is_ascii_digit()) {
                return false;
            }
        }
        SecretValueMode::NonPasswordGeneric => {
            let has_letter = residual.bytes().any(|b| b.is_ascii_alphabetic());
            let has_digit = residual.bytes().any(|b| b.is_ascii_digit());
            if !has_letter || !has_digit || is_all_upper_snake_ident(&residual) {
                return false;
            }
        }
    }
    meets_pure_threshold(&residual)
}

/// Returns `true` for `SCREAMING_SNAKE_CASE` environment/constant identifiers
/// (e.g. `ANTHROPIC_API_KEY_2`), while preserving underscore-free Base32/hex keys.
pub(crate) fn is_all_upper_snake_ident(val: &str) -> bool {
    let bytes = val.as_bytes();
    bytes
        .first()
        .is_some_and(|b| b.is_ascii_uppercase() || *b == b'_')
        && bytes.contains(&b'_')
        && bytes
            .iter()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || *b == b'_')
}

pub(crate) fn byte_diversity_and_entropy(bytes: &[u8]) -> (usize, f64) {
    let mut counts = [0u32; 256];
    let mut total: u32 = 0;
    for &b in bytes {
        if let Some(slot) = counts.get_mut(usize::from(b)) {
            *slot = slot.saturating_add(1);
            total = total.saturating_add(1);
        }
    }
    if total == 0 {
        return (0, 0.0);
    }
    let total_f = f64::from(total);
    let mut distinct: usize = 0;
    let mut entropy = 0.0;
    for count in counts {
        if count > 0 {
            distinct += 1;
            let p = f64::from(count) / total_f;
            entropy -= p * p.log2();
        }
    }
    (distinct, entropy)
}

/// Returns `true` for a standard 36-byte hyphenated UUID (`8-4-4-4-12` ASCII hex).
pub(crate) fn is_standard_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 36
        && b.iter().enumerate().all(|(i, &c)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                c == b'-'
            } else {
                c.is_ascii_hexdigit()
            }
        })
}

/// Returns `true` if `seg` is a purely ASCII-alphanumeric segment that looks random:
/// - length `>= min_len`,
/// - contains both at least one ASCII letter and at least one ASCII digit,
/// - switches between letter and digit at least 3 times,
/// - satisfies the §3.5 diversity and Shannon entropy bar (`distinct >= 6`, `entropy >= 3.0`).
pub(crate) fn looks_random_alnum_segment(seg: &str, min_len: usize) -> bool {
    let bytes = seg.as_bytes();
    if bytes.len() < min_len {
        return false;
    }

    let mut has_alpha = false;
    let mut has_digit = false;
    let mut alpha_digit_switches: usize = 0;
    let mut prev_class: u8 = 0; // 1 = alpha, 2 = digit

    for &b in bytes {
        let cur_class = if b.is_ascii_alphabetic() {
            has_alpha = true;
            1
        } else if b.is_ascii_digit() {
            has_digit = true;
            2
        } else {
            return false;
        };
        if prev_class != 0 && cur_class != prev_class {
            alpha_digit_switches += 1;
        }
        prev_class = cur_class;
    }

    if !has_alpha || !has_digit || alpha_digit_switches < 3 {
        return false;
    }

    let (distinct, entropy) = byte_diversity_and_entropy(bytes);
    distinct >= 6 && entropy >= 3.0
}

/// Returns `true` for spec-exempt placeholder values (§3.5):
/// `${标识符}`, `$(...)`, full-uppercase `$NAME`, `<placeholder>`, all `x`/`*`,
/// or an exact known `[REDACTED:<kind>]` placeholder.
pub(crate) fn is_exempt_placeholder_value(val: &str) -> bool {
    if is_exact_known_placeholder(val) {
        return true;
    }
    // `${标识符}` ONLY (never `${PWD:-secret}`).
    if let Some(inner) = val.strip_prefix("${").and_then(|s| s.strip_suffix('}'))
        && is_placeholder_identifier(inner)
    {
        return true;
    }
    // `$(...)`
    if let Some(inner) = val.strip_prefix("$(").and_then(|s| s.strip_suffix(')'))
        && !inner.is_empty()
        && !inner.contains(')')
    {
        return true;
    }
    // Full-uppercase `$NAME` (`[A-Z_][A-Z0-9_]*`).
    if let Some(name) = val.strip_prefix('$')
        && !name.is_empty()
        && name
            .as_bytes()
            .first()
            .is_some_and(|b| b.is_ascii_uppercase() || *b == b'_')
        && name
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
    {
        return true;
    }
    // `<placeholder>`
    if let Some(inner) = val.strip_prefix('<').and_then(|s| s.strip_suffix('>'))
        && !inner.is_empty()
        && !inner.contains(['<', '>'])
    {
        return true;
    }
    // All `x`/`X` or `*` (allowing separators `-`/`_`/` `)
    if val
        .chars()
        .all(|c| matches!(c, 'x' | 'X' | '*' | '-' | '_' | ' '))
        && val.chars().any(|c| matches!(c, 'x' | 'X' | '*'))
    {
        return true;
    }
    false
}

pub(crate) fn is_placeholder_identifier(s: &str) -> bool {
    let Some(&first) = s.as_bytes().first() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.')
}

pub(crate) fn is_valid_code_path(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    for dot_part in s.split('.') {
        if dot_part.is_empty() {
            return false;
        }
        for seg in dot_part.split("::") {
            let Some(&first) = seg.as_bytes().first() else {
                return false;
            };
            if !(first.is_ascii_alphabetic() || first == b'_') {
                return false;
            }
            if !seg.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                return false;
            }
        }
    }
    true
}

/// Returns `true` for digit-free dotted identifier paths (e.g. `process.env.OPENAI_API_KEY`,
/// `config.auth_token`) — never exempts digit-bearing strings like `Zx9k.Q2vLm8RtY4w`.
pub(crate) fn is_digit_free_dotted_ident(val: &str) -> bool {
    val.contains('.')
        && !val.bytes().any(|b| b.is_ascii_digit())
        && val
            .split('.')
            .all(|seg| !seg.is_empty() && seg.bytes().all(|b| b.is_ascii_alphabetic() || b == b'_'))
}

/// Returns `true` for filesystem paths starting with `/`, `./`, `../`, or `~/` where
/// NO path segment itself meets threshold + contains a digit (§3.5, M1-100).
pub(crate) fn is_exempt_fs_path(val: &str) -> bool {
    let has_prefix = val.starts_with('/')
        || val.starts_with("./")
        || val.starts_with("../")
        || val.starts_with("~/");
    if !has_prefix || val.len() < 2 || val.contains(['=', '+']) {
        return false;
    }
    if !val
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-' | b'@' | b'~'))
    {
        return false;
    }
    !val.split('/')
        .any(|seg| meets_secret_threshold(seg, SecretValueMode::RequireDigit))
}
