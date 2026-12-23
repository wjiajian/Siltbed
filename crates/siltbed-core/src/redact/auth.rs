//! HTTP authentication headers (`Authorization`, `Proxy-Authorization`, `Digest`,
//! `Negotiate`, `AWS4-HMAC-SHA256`, etc.), standalone `Bearer <token>`, and
//! `Cookie` / `Set-Cookie` scanners (§3.5).

use regex::{Match, Regex, RegexBuilder};

use crate::redact::primitives::{
    ByteMatch, OpeningQuote, QuoteDelim, SecretValueMode, count_backslashes_before,
    count_backslashes_forward, is_any_quote_char, is_exact_known_placeholder,
    is_exempt_placeholder_value, is_inline_ws, is_placeholder_identifier,
    match_known_placeholder_at, meets_secret_threshold, scan_quoted_value, skip_inline_ws,
    skip_key_closing_syntax, skip_python_string_prefix, try_parse_opening_quote,
};
use crate::redact::{RedactError, RedactKind};

const AUTH_HEADER_KEY_PATTERN: &str = r"(?i)(?:proxy-)?authorization";
const STANDALONE_BEARER_PATTERN: &str = r"(?i)bearer";
const COOKIE_HEADER_KEY_PATTERN: &str = r"(?i)(?:set-)?cookie";

pub(crate) struct CompiledAuthScanners {
    auth_key: Regex,
    standalone_bearer: Regex,
    cookie_key: Regex,
}

impl CompiledAuthScanners {
    pub(crate) fn compile(size_limit: usize, dfa_size_limit: usize) -> Result<Self, RedactError> {
        let build = |name: &'static str, pat: &str| -> Result<Regex, RedactError> {
            RegexBuilder::new(pat)
                .size_limit(size_limit)
                .dfa_size_limit(dfa_size_limit)
                .build()
                .map_err(|_| RedactError::RuleCompileFailed { rule: name })
        };
        Ok(Self {
            auth_key: build("auth_header_key", AUTH_HEADER_KEY_PATTERN)?,
            standalone_bearer: build("standalone_bearer", STANDALONE_BEARER_PATTERN)?,
            cookie_key: build("cookie_header_key", COOKIE_HEADER_KEY_PATTERN)?,
        })
    }

    pub(crate) fn scan_all(&self, text: &str, out: &mut Vec<ByteMatch>) {
        scan_headers(text, &self.auth_key, false, read_auth_header, out);
        self.scan_standalone_bearer(text, out);
        scan_headers(text, &self.cookie_key, true, read_cookie_header, out);
    }

    fn scan_standalone_bearer(&self, text: &str, out: &mut Vec<ByteMatch>) {
        let mut reads = LineReads::default();
        for m in self.standalone_bearer.find_iter(text) {
            let pos = skip_inline_ws(text, m.end());
            if pos == m.end() || !has_boundaries(text.as_bytes(), m.start(), m.end(), false) {
                continue;
            }
            let (start, end) = match try_parse_opening_quote(text, pos) {
                Some(open) => {
                    if let Some(line_end) = reads.exhausted(text, pos) {
                        push_auth_match(text, pos, line_end, out);
                        continue;
                    }
                    let (start, end, _) = scan_quoted_value(text, open);
                    (start, end)
                }
                None => (pos, scan_unquoted_credential_end(text, pos)),
            };
            if text.get(start..end).is_some_and(|cred| {
                !is_exempt_auth_literal(cred)
                    && meets_secret_threshold(cred, SecretValueMode::RequireDigit)
            }) {
                push_auth_match(text, start, end, out);
            }
        }
    }
}

/// Values on one line that may each be read to the end of the line. Their number has to be
/// bounded; whatever follows the last one is redacted unread.
const MAX_READS_PER_LINE: usize = 8;

#[derive(Default)]
struct LineReads {
    line_end: usize,
    count: usize,
}

impl LineReads {
    /// Count the value at `pos`, which must not decrease between calls. Returns the end of its
    /// line once that line has been read too often.
    fn exhausted(&mut self, text: &str, pos: usize) -> Option<usize> {
        if pos >= self.line_end {
            self.line_end = text
                .get(pos..)
                .and_then(|rest| rest.find(['\r', '\n']))
                .map_or(text.len(), |rel| pos + rel);
            self.count = 0;
        }
        self.count += 1;
        (self.count > MAX_READS_PER_LINE).then_some(self.line_end)
    }
}

/// A header name with its separator.
struct Header {
    key_start: usize,
    /// Where the whitespace and opening quote leading into the name begin.
    lead_in: usize,
    key_quoted: bool,
    is_set_cookie: bool,
    value_pos: usize,
}

impl Header {
    fn parse(text: &str, key: &Match<'_>, is_cookie: bool) -> Option<Self> {
        let (key_start, key_end) = (key.start(), key.end());
        if !has_boundaries(text.as_bytes(), key_start, key_end, is_cookie) {
            return None;
        }
        let after_close = skip_key_closing_syntax(text, key_end);
        let sep_end = match_header_separator(text, after_close, !is_cookie)?;
        let lead = text.get(..key_start)?.trim_end_matches(is_inline_ws);
        let lead = lead
            .strip_suffix(is_any_quote_char)
            .map_or(lead, |l| l.trim_end_matches('\\'));
        Some(Self {
            key_start,
            lead_in: lead.len(),
            key_quoted: after_close != skip_inline_ws(text, key_end),
            is_set_cookie: key.as_str().eq_ignore_ascii_case("set-cookie"),
            value_pos: skip_inline_ws(text, sep_end),
        })
    }
}

/// Read every header as if it were the only one, and again up to each later one on its line. What
/// looks like a header may be part of the value (`Cookie: cookie=…`), so no single one of them is
/// taken for its end. Neither a header nor its value is ever skipped because an earlier header was
/// read across it, so a credential protected on its own stays protected on a line with others
/// (M1-221, M1-230, M1-240, M1-241, M1-250, M1-251).
fn scan_headers(
    text: &str,
    key: &Regex,
    is_cookie: bool,
    read: fn(&str, &Header, &[Header], &mut Vec<ByteMatch>),
    out: &mut Vec<ByteMatch>,
) {
    let headers: Vec<Header> = key
        .find_iter(text)
        .filter_map(|m| Header::parse(text, &m, is_cookie))
        .collect();
    let mut reads = LineReads::default();
    for (idx, header) in headers.iter().enumerate() {
        if let Some(line_end) = reads.exhausted(text, header.value_pos) {
            push_auth_match(text, header.value_pos, line_end, out);
        } else {
            read(text, header, headers.get(idx + 1..).unwrap_or(&[]), out);
        }
    }
}

fn push_auth_match(text: &str, start: usize, end: usize, out: &mut Vec<ByteMatch>) {
    if text
        .get(start..end)
        .is_some_and(|val| !val.is_empty() && !is_exact_known_placeholder(val))
    {
        out.push(ByteMatch {
            start,
            end,
            kind: RedactKind::AuthHeader,
        });
    }
}

fn has_boundaries(bytes: &[u8], start: usize, end: usize, exclude_hyphen: bool) -> bool {
    let is_word = |&b: &u8| b.is_ascii_alphanumeric() || b == b'_' || (exclude_hyphen && b == b'-');
    (start == 0 || !bytes.get(start - 1).is_some_and(is_word))
        && !bytes.get(end).is_some_and(is_word)
}

fn match_header_separator(text: &str, pos: usize, allow_comma: bool) -> Option<usize> {
    if text.get(pos..pos + 2) == Some("=>") {
        return Some(pos + 2);
    }
    let ch = text.get(pos..)?.chars().next()?;
    if matches!(ch, ':' | '：' | '=' | '＝') || (allow_comma && ch == ',') {
        Some(pos + ch.len_utf8())
    } else {
        None
    }
}

/// The quote that ends a header value, with its escape depth: the one opened right before the
/// value, or else the one opened before the header name.
///
/// The first is certain. So is the second when it is a Chinese quote, which has a direction, or an
/// ASCII quote that touches the header name, which normally opens. Any other ASCII quote may
/// equally close an earlier string (`"tag=" Authorization: …`), and no local context settles
/// which. Such a header is read both ways and the redactions are united: more may go, but never
/// less (M1-200, M1-210, M1-220).
#[derive(Debug, Clone, Copy)]
struct Enclosing {
    quote: Option<(QuoteDelim, usize)>,
    certain: bool,
    opens_value: bool,
}

impl Enclosing {
    const NONE: Self = Self {
        quote: None,
        certain: true,
        opens_value: false,
    };

    /// Where the value starts, past its own opening quote, and what encloses it.
    fn of_value(text: &str, header: &Header) -> (usize, Self) {
        let val_pos = header.value_pos;
        match try_parse_opening_quote(text, val_pos) {
            Some(open) => {
                let enclosing = Self {
                    quote: Some((open.delim, open.open_bs)),
                    certain: true,
                    opens_value: true,
                };
                (open.inner_start, enclosing)
            }
            None if header.key_quoted => (val_pos, Self::NONE),
            None => (val_pos, Self::before_key(text, header.key_start)),
        }
    }

    fn before_key(text: &str, key_start: usize) -> Self {
        let prefix = text.get(..key_start).unwrap_or("");
        let trimmed = prefix.trim_end_matches(is_inline_ws);
        let Some((ch, delim)) = trimmed
            .chars()
            .next_back()
            .and_then(|ch| QuoteDelim::from_open_char(ch).map(|delim| (ch, delim)))
        else {
            return Self::NONE;
        };
        let quote_pos = trimmed.len() - ch.len_utf8();
        let open_bs = count_backslashes_before(text.as_bytes(), 0, quote_pos);
        let before = trimmed.get(..quote_pos - open_bs).unwrap_or("");
        let may_close =
            before.ends_with(|p: char| p.is_ascii_alphanumeric() || matches!(p, ']' | ')' | '}'));
        Self {
            quote: Some((delim, open_bs)),
            certain: !delim.is_ascii() || (trimmed.len() == prefix.len() && !may_close),
            opens_value: false,
        }
    }

    /// Every reading to evaluate: the quote encloses the header, and, unless certain, it does not.
    fn readings(self) -> impl Iterator<Item = Option<(QuoteDelim, usize)>> {
        std::iter::once(self.quote).chain((!self.certain).then_some(None))
    }
}

/// The ends of the header value at `start`: its own, and every later header before that. Those are
/// on the same line; past the first few, `scan_headers` redacts the rest of the line anyway.
fn header_body_ends<'a>(
    text: &str,
    start: usize,
    later: &'a [Header],
    enclosing: Option<(QuoteDelim, usize)>,
    stop_on_unmatched_rbrace: bool,
) -> impl Iterator<Item = usize> + 'a {
    let end = find_header_body_end(text, start, enclosing, stop_on_unmatched_rbrace);
    let cuts = later
        .iter()
        .take(MAX_READS_PER_LINE)
        .map(|header| header.lead_in)
        .skip_while(move |&cut| cut <= start)
        .take_while(move |&cut| cut < end);
    std::iter::once(end).chain(cuts)
}

fn find_header_body_end(
    text: &str,
    start: usize,
    enclosing: Option<(QuoteDelim, usize)>,
    stop_on_unmatched_rbrace: bool,
) -> usize {
    let bytes = text.as_bytes();
    let mut brace_depth: usize = 0;

    if let Some(tail) = text.get(start..) {
        for (rel, ch) in tail.char_indices() {
            let abs = start + rel;
            if matches!(ch, '\r' | '\n') {
                return abs;
            }
            if let Some((delim, open_bs)) = enclosing
                && ch == delim.closing_char()
            {
                let bs_before = count_backslashes_before(bytes, start, abs);
                if bs_before <= open_bs {
                    return abs - bs_before;
                }
                if open_bs == 0 && delim.is_ascii() && bs_before.is_multiple_of(2) {
                    return abs;
                }
            }
            if stop_on_unmatched_rbrace {
                if ch == '{' {
                    brace_depth += 1;
                } else if ch == '}' {
                    if brace_depth == 0 {
                        // §3.5 (M1-184): Only terminate on unmatched `}` when followed by
                        // EOF, whitespace, quote, `,`, `;`, or another closing bracket.
                        let next_stops = text
                            .get(abs + 1..)
                            .and_then(|s| s.chars().next())
                            .is_none_or(|n| {
                                n.is_whitespace()
                                    || is_any_quote_char(n)
                                    || matches!(n, ',' | ';' | ')' | ']' | '}')
                            });
                        if next_stops {
                            return abs;
                        }
                    } else {
                        brace_depth -= 1;
                    }
                }
            }
        }
    }
    text.len()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AuthScheme {
    SingleToken,
    Digest,
}

fn parse_auth_scheme(text: &str, pos: usize) -> Option<(AuthScheme, usize)> {
    const SCHEMES: &[(&str, AuthScheme)] = &[
        ("bearer", AuthScheme::SingleToken),
        ("basic", AuthScheme::SingleToken),
        ("token", AuthScheme::SingleToken),
        ("apikey", AuthScheme::SingleToken),
        ("digest", AuthScheme::Digest),
    ];
    let tail = text.get(pos..)?;
    for &(name, kind) in SCHEMES {
        if tail
            .get(..name.len())
            .is_some_and(|p| p.eq_ignore_ascii_case(name))
        {
            let after = pos + name.len();
            let next_pos = skip_inline_ws(text, after);
            if next_pos > after {
                return Some((kind, next_pos));
            }
        }
    }
    None
}

fn read_auth_header(text: &str, header: &Header, later: &[Header], out: &mut Vec<ByteMatch>) {
    let (start, enclosing) = Enclosing::of_value(text, header);
    let start = skip_inline_ws(text, start);
    let schemed = parse_auth_scheme(text, start);
    for quote in enclosing.readings() {
        if let Some(schemed) = schemed {
            scan_schemed_auth(text, schemed, quote, out);
            continue;
        }
        // Any other scheme, or none.
        for end in header_body_ends(text, start, later, quote, !enclosing.opens_value) {
            if !redact_unschemed_body(text, start, end, out)
                && quote.is_none()
                && let Some(token) = text.get(start..end).and_then(lone_token_before_quote)
            {
                push_auth_match(text, start, start + token.len(), out);
            }
        }
    }
}

fn read_cookie_header(text: &str, header: &Header, later: &[Header], out: &mut Vec<ByteMatch>) {
    let (start, enclosing) = Enclosing::of_value(text, header);
    for quote in enclosing.readings() {
        for end in header_body_ends(text, start, later, quote, false) {
            scan_cookie_body(text, start, end, header.is_set_cookie, out);
        }
    }
}

fn scan_schemed_auth(
    text: &str,
    (scheme, cred_pos): (AuthScheme, usize),
    enclosing: Option<(QuoteDelim, usize)>,
    out: &mut Vec<ByteMatch>,
) {
    if scheme == AuthScheme::Digest {
        let body_end = find_header_body_end(text, cred_pos, enclosing, false);
        let cred_end = trim_end_inline_ws(text, cred_pos.min(body_end), body_end);
        push_auth_match(text, cred_pos, cred_end, out);
        return;
    }

    // M1-185: the closing quote of `"Authorization: Bearer r"` must not be misread as the
    // Python string prefix `r"`. Decided from the quote itself in $O(1)$: scanning ahead for
    // the header's end would be quadratic on repeated headers behind unclosed quotes.
    let closes_header = |open: &OpeningQuote| {
        enclosing.is_some_and(|(delim, bs)| {
            delim.is_ascii()
                && delim == open.delim
                && (open.open_bs <= bs || (bs == 0 && open.open_bs.is_multiple_of(2)))
        })
    };
    let quoted = try_parse_opening_quote(text, cred_pos)
        .filter(|open| !closes_header(open))
        .map(|open| {
            let (inner_s, val_e, next) = scan_quoted_value(text, open);
            let has_prefix = skip_python_string_prefix(text.as_bytes(), cred_pos) != cred_pos;
            let interpolated =
                next > val_e && text.get(inner_s..val_e).is_some_and(is_brace_interpolation);
            // `r"…"` may be a Python literal or the credential `r` before an unrelated
            // quote (M1-192), so cover the letters as well.
            let start = if has_prefix && !interpolated {
                cred_pos
            } else {
                inner_s
            };
            (start, val_e)
        });
    let (cred_s, cred_e) = quoted.unwrap_or_else(|| {
        let end = scan_unquoted_credential_end(text, cred_pos);
        (
            cred_pos,
            keep_closing_quote_escapes(text, cred_pos, end, enclosing),
        )
    });
    if !text.get(cred_s..cred_e).is_some_and(is_brace_interpolation) {
        push_auth_match(text, cred_s, cred_e, out);
    }
}

/// Redact the whole body once one segment of it qualifies.
fn redact_unschemed_body(text: &str, start: usize, end: usize, out: &mut Vec<ByteMatch>) -> bool {
    let end = trim_end_inline_ws(text, start.min(end), end);
    let qualifies = text
        .get(start..end)
        .is_some_and(should_redact_other_or_unschemed_auth);
    if qualifies {
        out.push(ByteMatch {
            start,
            end,
            kind: RedactKind::AuthHeader,
        });
    }
    qualifies
}

/// A lone credential followed by a quote most likely ends a string opened somewhere before the
/// header (`"note Authorization: …" tail`), so it is judged without what comes after.
fn lone_token_before_quote(body: &str) -> Option<&str> {
    let (token, rest) =
        body.split_at_checked(body.find(|c: char| c.is_whitespace() || is_any_quote_char(c))?)?;
    let token = token.trim_end_matches('\\');
    let quote_follows = rest
        .trim_start_matches(is_inline_ws)
        .trim_start_matches('\\')
        .starts_with(is_any_quote_char);
    (quote_follows
        && !is_exempt_auth_literal(token)
        && meets_secret_threshold(token, SecretValueMode::Base))
    .then_some(token)
}

/// Shrink `end` so the backslashes escaping the header's own closing quote (`\\\"`) survive.
/// The closing quote may carry fewer of them than the opening one (M1-191).
fn keep_closing_quote_escapes(
    text: &str,
    start: usize,
    end: usize,
    enclosing: Option<(QuoteDelim, usize)>,
) -> usize {
    let bytes = text.as_bytes();
    let quote_pos = end + count_backslashes_forward(bytes, end);
    let Some((_, open_bs)) = enclosing.filter(|(delim, _)| {
        text.get(quote_pos..)
            .is_some_and(|t| t.starts_with(delim.closing_char()))
    }) else {
        return end;
    };
    let escapes = count_backslashes_before(bytes, start, quote_pos).min(open_bs);
    end.min(quote_pos - escapes).max(start)
}

fn should_redact_other_or_unschemed_auth(body: &str) -> bool {
    if body.is_empty() || is_exempt_auth_literal(body) {
        return false;
    }
    let mut ws_iter = body.split(is_inline_ws).filter(|s| !s.is_empty());
    let Some(first) = ws_iter.next() else {
        return false;
    };
    if ws_iter.next().is_none()
        && !is_exempt_auth_literal(first)
        && meets_secret_threshold(first, SecretValueMode::Base)
    {
        return true;
    }
    let qualifies = |seg: &str| {
        !seg.is_empty()
            && !is_exempt_auth_literal(seg)
            && meets_secret_threshold(seg, SecretValueMode::RequireDigit)
    };
    // §3.5 (补 1): Two ways to split segments — EITHER whitespace-only OR whitespace/`,`/`;`/quote
    // qualifies (so `Authorization:correct7horse,batterystaple text` and `Negotiate a,b` redact).
    let ws_match = body
        .split(is_inline_ws)
        .filter(|s| !s.is_empty())
        .any(qualifies);
    if ws_match {
        return true;
    }
    body.split(|c: char| is_inline_ws(c) || is_any_quote_char(c) || matches!(c, ',' | ';'))
        .filter(|s| !s.is_empty())
        .any(|seg| {
            qualifies(seg)
                || seg
                    .split_once('=')
                    .is_some_and(|(_, rhs)| !rhs.bytes().all(|b| b == b'=') && qualifies(rhs))
        })
}

fn scan_cookie_body(
    text: &str,
    body_start: usize,
    body_end: usize,
    is_set_cookie: bool,
    out: &mut Vec<ByteMatch>,
) {
    let Some(body) = text.get(body_start..body_end) else {
        return;
    };
    let mut seg_start_rel: usize = 0;
    for seg_idx in 0usize.. {
        let rem = body.get(seg_start_rel..).unwrap_or("");
        let (seg_rel_end, more) = match rem.find(';') {
            Some(rel) => (seg_start_rel + rel, true),
            None => (body.len(), false),
        };
        scan_single_cookie_segment(
            text,
            body_start + seg_start_rel,
            body_start + seg_rel_end,
            is_set_cookie && seg_idx >= 1,
            out,
        );
        if !more {
            break;
        }
        seg_start_rel = seg_rel_end + 1;
    }
}

fn scan_single_cookie_segment(
    text: &str,
    seg_start: usize,
    seg_end: usize,
    allow_response_attrs: bool,
    out: &mut Vec<ByteMatch>,
) {
    let Some(seg) = text.get(seg_start..seg_end) else {
        return;
    };
    let Some(eq_rel) = seg.find('=') else {
        return;
    };
    let name = seg.get(..eq_rel).unwrap_or("").trim();
    if name.is_empty() || (allow_response_attrs && is_set_cookie_attribute(name)) {
        return;
    }
    let mut val_s = skip_inline_ws(text, seg_start + eq_rel + 1).min(seg_end);
    let mut val_e = trim_end_inline_ws(text, val_s, seg_end);
    if let Some(raw) = text.get(val_s..val_e)
        && raw.len() >= 2
        && raw.starts_with('"')
        && raw.ends_with('"')
    {
        val_s += 1;
        val_e -= 1;
    }
    if val_e > val_s
        && let Some(val) = text.get(val_s..val_e)
        && !is_exact_known_placeholder(val)
        && !is_exempt_placeholder_value(val)
        && meets_secret_threshold(val, SecretValueMode::Base)
    {
        out.push(ByteMatch {
            start: val_s,
            end: val_e,
            kind: RedactKind::AuthHeader,
        });
    }
}

fn is_set_cookie_attribute(name: &str) -> bool {
    name.eq_ignore_ascii_case("path")
        || name.eq_ignore_ascii_case("domain")
        || name.eq_ignore_ascii_case("expires")
        || name.eq_ignore_ascii_case("max-age")
        || name.eq_ignore_ascii_case("samesite")
        || name.eq_ignore_ascii_case("secure")
        || name.eq_ignore_ascii_case("httponly")
}

/// Scan an unquoted auth-scheme credential up to whitespace, quote, or non-ASCII char,
/// then strip only trailing closing brackets and `,`/`;` without trimming known placeholders
/// (§3.5, M1-166).
fn scan_unquoted_credential_end(text: &str, start: usize) -> usize {
    let bytes = text.as_bytes();
    let mut pos = start;
    let mut min_end = start;
    while pos < text.len() {
        if let Some(after_ph) = match_known_placeholder_at(text, pos) {
            pos = after_ph;
            min_end = after_ph;
            continue;
        }
        let Some(ch) = text.get(pos..).and_then(|s| s.chars().next()) else {
            break;
        };
        if !ch.is_ascii()
            || ch.is_whitespace()
            || is_any_quote_char(ch)
            || (ch == '\\'
                && bytes
                    .get(pos + 1)
                    .is_some_and(|&b| matches!(b, b'"' | b'\'' | b'`')))
        {
            break;
        }
        pos += ch.len_utf8();
    }
    let mut end = pos;
    while end > min_end
        && bytes
            .get(end - 1)
            .is_some_and(|&b| matches!(b, b')' | b']' | b'}' | b',' | b';'))
    {
        end -= 1;
    }
    end
}

fn trim_end_inline_ws(text: &str, start: usize, end: usize) -> usize {
    text.get(start..end)
        .map_or(end, |s| start + s.trim_end_matches(is_inline_ws).len())
}

fn is_exempt_auth_literal(val: &str) -> bool {
    is_exact_known_placeholder(val)
        || is_exempt_placeholder_value(val)
        || is_brace_interpolation(val)
}

fn is_brace_interpolation(val: &str) -> bool {
    val.strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
        .is_some_and(is_placeholder_identifier)
}
