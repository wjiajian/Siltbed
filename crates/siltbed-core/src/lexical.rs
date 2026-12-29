//! CJK classification, three-column tokenization (`bi`, `uni`, `ident`), and
//! injection-safe FTS5 query construction per §3.6.

use std::collections::HashSet;
use std::ops::Range;

use crate::recall::MAX_RECALL_QUERY_CHARS;

/// Monotonic tokenizer version stored in `index_meta.tokenizer_version`.
/// Bump whenever tokenization rules change so `index.db` triggers full rebuild.
pub const INDEX_TOKENIZER_VERSION: u32 = 7;

/// Longer tokens are left out, because no query can ask for them. This also limits how far around a
/// part of a text one has to look to know its tokens.
const MAX_TOKEN_CHARS: usize = MAX_RECALL_QUERY_CHARS;

#[cfg(test)]
thread_local! {
    static SCAN_STEPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_scan_steps() {
    SCAN_STEPS.with(|c| c.set(0));
}

#[cfg(test)]
pub(crate) fn scan_steps() -> usize {
    SCAN_STEPS.with(std::cell::Cell::get)
}

#[cfg(test)]
pub(crate) fn record_scan_steps(n: usize) {
    SCAN_STEPS.with(|c| c.set(c.get().saturating_add(n)));
}

#[cfg(not(test))]
#[inline]
pub(crate) fn record_scan_steps(_n: usize) {}

/// Returns `true` if `ch` is a CJK ideograph (including Extensions A–J and
/// Compatibility blocks), Hiragana, Katakana (excluding punctuation), or
/// Hangul letter/syllable.
///
/// Only covers lexical script characters (not CJK punctuation) so punctuation
/// cleanly breaks CJK bigram runs.
pub fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x1100..=0x11FF       // Hangul Jamo
        | 0x3040..=0x309F     // Hiragana
        | 0x30A1..=0x30FA     // Katakana (without the double hyphen U+30A0 and the middle dot U+30FB)
        | 0x30FC..=0x30FF     // Katakana (after the middle dot)
        | 0x3130..=0x318F     // Hangul Compatibility Jamo
        | 0x31F0..=0x31FF     // Katakana Phonetic Extensions
        | 0x3400..=0x4DBF     // CJK Unified Ideographs Extension A
        | 0x4E00..=0x9FFF     // CJK Unified Ideographs
        | 0xA960..=0xA97F     // Hangul Jamo Extended-A
        | 0xAC00..=0xD7AF     // Hangul Syllables
        | 0xD7B0..=0xD7FF     // Hangul Jamo Extended-B
        | 0xF900..=0xFAFF     // CJK Compatibility Ideographs
        | 0xFF66..=0xFF9F     // Halfwidth Katakana
        | 0x1AFF0..=0x1B16F   // Kana Extended-B, Kana Supplement, Extended-A, Small Kana Extension
        | 0x20000..=0x2A6DF   // CJK Unified Ideographs Extension B
        | 0x2A700..=0x2B73F   // CJK Unified Ideographs Extension C
        | 0x2B740..=0x2B81F   // CJK Unified Ideographs Extension D
        | 0x2B820..=0x2CEAF   // CJK Unified Ideographs Extension E
        | 0x2CEB0..=0x2EBEF   // CJK Unified Ideographs Extension F
        | 0x2EBF0..=0x2EE5F   // CJK Unified Ideographs Extension I
        | 0x2F800..=0x2FA1F   // CJK Compatibility Ideographs Supplement
        | 0x30000..=0x3134F   // CJK Unified Ideographs Extension G
        | 0x31350..=0x323AF   // CJK Unified Ideographs Extension H
        | 0x323B0..=0x33479   // CJK Unified Ideographs Extension J (M1-98)
    )
}

/// Target column in `docs_fts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FtsColumn {
    Bi,
    Uni,
    Ident,
}

impl FtsColumn {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Bi => "bi",
            Self::Uni => "uni",
            Self::Ident => "ident",
        }
    }
}

/// Single escaped query term targeting one FTS5 column.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct QueryTerm {
    pub column: FtsColumn,
    pub term: String,
}

/// Built FTS5 `MATCH` expression together with its structured query terms.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FtsQuery {
    pub expression: String,
    pub terms: Vec<QueryTerm>,
}

/// Tokenchars preserved by `docs_fts`'s `ascii` tokenizer configuration.
fn is_ident_char(ch: char) -> bool {
    !is_cjk(ch)
        && (ch.is_alphanumeric()
            || matches!(ch, '_' | '-' | '.' | '/' | ':' | '@' | '#' | '+' | '$'))
}

/// A word of a text as `docs_fts` knows it, and the bytes of the text that it stands for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    pub column: FtsColumn,
    pub term: String,
    pub bytes: Range<usize>,
}

/// Tokenize text for `docs_fts(bi, uni, ident)`:
/// - `bi`: adjacent CJK bigrams from each contiguous CJK run;
/// - `uni`: individual CJK characters;
/// - `ident`: lowercased non-CJK words plus their camelCase, `snake_case`, kebab-case and path
///   splits, each once per word.
pub fn tokenize(text: &str) -> Vec<Token> {
    tokenize_part(text, 0..text.len())
}

/// Maximum `HashSet` capacity retained across identifier runs in [`tokenize_part`].
/// Larger runs drop their table so subsequent short runs do not pay `O(large_capacity)` clears.
const MAX_REUSED_RUN_SET_CAPACITY: usize = 32;

/// The tokens of the whole `text` that lie within the bytes `part` of it. If `part` ends in the
/// middle of a word, that does not make another word of what is in front of the cut.
pub fn tokenize_part(text: &str, part: Range<usize>) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut terms_of_run = HashSet::new();
    for (script, run) in runs(text, widen(text, &part, 2 * MAX_TOKEN_CHARS)) {
        if !terms_of_run.is_empty() {
            record_scan_steps(terms_of_run.capacity());
            if terms_of_run.capacity() > MAX_REUSED_RUN_SET_CAPACITY {
                terms_of_run = HashSet::new();
            } else {
                terms_of_run.clear();
            }
        }
        for_each_token(text, script, run, &part, |column, bytes| {
            if bytes.start < part.start || bytes.end > part.end {
                return;
            }
            let Some(term) = term_of(text.get(bytes.clone()).unwrap_or("")) else {
                return;
            };
            if script == Script::Cjk || terms_of_run.insert(term.clone()) {
                tokens.push(Token {
                    column,
                    term,
                    bytes,
                });
            }
        });
    }
    record_scan_steps(terms_of_run.capacity());
    tokens
}

/// Like [`tokenize_part`], but restricts context lookaround (`widen`) to `bounds` (a byte range
/// containing `part`, such as one kept segment between removed T3 ranges). Characters outside
/// `bounds` neither leak into tokens nor suppress/distort tokens touching the boundary (§16.2).
///
/// Returned [`Token::bytes`] remain byte offsets into `text`.
pub fn tokenize_part_in_bounds(text: &str, bounds: Range<usize>, part: Range<usize>) -> Vec<Token> {
    if bounds.start >= bounds.end || part.start >= part.end {
        return Vec::new();
    }
    let clamped_start = part.start.clamp(bounds.start, bounds.end);
    let clamped_end = part.end.clamp(clamped_start, bounds.end);
    if clamped_start >= clamped_end {
        return Vec::new();
    }
    let Some(slice) = text.get(bounds.clone()) else {
        return Vec::new();
    };
    let local_part = (clamped_start - bounds.start)..(clamped_end - bounds.start);
    let mut tokens = tokenize_part(slice, local_part);
    for token in &mut tokens {
        token.bytes.start += bounds.start;
        token.bytes.end += bounds.start;
    }
    tokens
}

/// Where the first of the tokens starts that a cut at the byte `at` would split, or `at` itself.
/// Pairs of CJK characters do not count.
pub fn start_of_split_token(text: &str, at: usize) -> usize {
    let around = widen(text, &(at..at), MAX_TOKEN_CHARS);
    let tokens = tokenize_part(text, around).into_iter();
    tokens
        .map(|token| token.bytes)
        .filter(|bytes| bytes.start < at && at < bytes.end)
        .fold(at, |first, bytes| first.min(bytes.start))
}

/// All terms of one column, as `docs_fts` takes them.
pub fn column_text(tokens: &[Token], column: FtsColumn) -> String {
    let terms = tokens.iter().filter(|token| token.column == column);
    let terms: Vec<&str> = terms.map(|token| token.term.as_str()).collect();
    terms.join(" ")
}

/// `part` with up to `chars` more characters on both sides, as long as they continue a word that
/// `part` cuts.
fn widen(text: &str, part: &Range<usize>, chars: usize) -> Range<usize> {
    let before = text.get(..part.start).unwrap_or("").chars().rev();
    let after = text.get(part.end..).unwrap_or("").chars();
    let length = |chars: &mut dyn Iterator<Item = char>| -> usize {
        chars
            .take_while(|ch| {
                record_scan_steps(1);
                is_ident_char(*ch)
            })
            .map(char::len_utf8)
            .sum()
    };
    part.start - length(&mut before.take(chars))..part.end + length(&mut after.take(chars))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Script {
    Cjk,
    Ident,
}

fn script_of(ch: char) -> Option<Script> {
    if is_cjk(ch) {
        Some(Script::Cjk)
    } else {
        is_ident_char(ch).then_some(Script::Ident)
    }
}

/// The longest stretches of characters of one script within `part`.
fn runs(text: &str, part: Range<usize>) -> impl Iterator<Item = (Script, Range<usize>)> {
    let mut chars = text
        .get(part.clone())
        .unwrap_or("")
        .char_indices()
        .map(move |(at, ch)| (part.start + at, ch))
        .peekable();
    std::iter::from_fn(move || {
        loop {
            let (start, first) = chars.next()?;
            record_scan_steps(1);
            let Some(script) = script_of(first) else {
                continue;
            };
            let mut end = start + first.len_utf8();
            while let Some((at, ch)) = chars.next_if(|(_, ch)| script_of(*ch) == Some(script)) {
                record_scan_steps(1);
                end = at + ch.len_utf8();
            }
            return Some((script, start..end));
        }
    })
}

/// Call `add` for everything in `run` that may be a token.
fn for_each_token(
    text: &str,
    script: Script,
    run: Range<usize>,
    part: &Range<usize>,
    mut add: impl FnMut(FtsColumn, Range<usize>),
) {
    match script {
        Script::Ident => for_each_word(text, run, part, &mut |word| add(FtsColumn::Ident, word)),
        Script::Cjk => {
            let mut previous = None;
            for (at, ch) in text.get(run.clone()).unwrap_or("").char_indices() {
                let start = run.start + at;
                let end = start + ch.len_utf8();
                add(FtsColumn::Uni, start..end);
                if let Some(previous) = previous.replace(start) {
                    add(FtsColumn::Bi, previous..end);
                }
            }
        }
    }
}

/// What `docs_fts` knows `word` as, if a query can ask for it.
///
/// Lowercases per character without context and folds `ς` to `σ` so `docs_fts` (configured with
/// the `ascii` tokenizer, which keeps non-ASCII bytes verbatim) stores the exact same terms.
fn term_of(word: &str) -> Option<String> {
    if word.is_ascii() {
        if word.len() > MAX_TOKEN_CHARS || !word.bytes().any(|b| b.is_ascii_alphanumeric()) {
            return None;
        }
        return Some(word.to_ascii_lowercase());
    }
    let is_too_long = word.len() > MAX_TOKEN_CHARS && word.chars().nth(MAX_TOKEN_CHARS).is_some();
    let is_wanted = !is_too_long && word.chars().any(char::is_alphanumeric);
    if !is_wanted {
        return None;
    }
    if word.chars().all(is_cjk) {
        return Some(word.to_string());
    }
    let mut out = String::with_capacity(word.len());
    for ch in word.chars() {
        if ch.is_ascii() {
            out.push(ch.to_ascii_lowercase());
        } else if ch == 'ς' {
            out.push('σ');
        } else {
            out.extend(ch.to_lowercase());
        }
    }
    Some(out)
}

/// Escape an arbitrary string as a single quoted FTS5 term (`"..."`, doubling `"`).
pub fn escape_fts_term(term: &str) -> String {
    let mut out = String::with_capacity(term.len() + 2);
    out.push('"');
    for ch in term.chars() {
        if ch == '"' {
            out.push('"');
            out.push('"');
        } else {
            out.push(ch);
        }
    }
    out.push('"');
    out
}

/// Build an injection-safe FTS5 `MATCH` query from arbitrary user input.
///
/// - Contiguous CJK segments of length >= 2 query `bi`; length 1 query `uni`.
/// - Non-CJK tokens query `ident` (preserving original identifier forms and splits,
///   while keeping version numbers whole).
/// - Every term is double-quoted and escaped; clauses are joined with `OR`.
/// - Returns `None` when the input contains no searchable tokens.
pub fn build_fts_query(query: &str) -> Option<FtsQuery> {
    let mut terms: Vec<QueryTerm> = Vec::new();
    let mut seen: HashSet<QueryTerm> = HashSet::new();
    let whole = 0..query.len();
    for (script, run) in runs(query, whole.clone()) {
        let has_pairs = query
            .get(run.clone())
            .is_some_and(|run| run.chars().nth(1).is_some());
        for_each_token(query, script, run, &whole, |column, bytes| {
            if column == FtsColumn::Uni && has_pairs {
                return;
            }
            if let Some(term) = query.get(bytes).and_then(term_of) {
                let term = QueryTerm { column, term };
                if seen.insert(term.clone()) {
                    terms.push(term);
                }
            }
        });
    }
    if terms.is_empty() {
        return None;
    }

    let expression = match_any(&terms);
    Some(FtsQuery { expression, terms })
}

/// An FTS5 expression for documents with at least one of `terms`.
pub fn match_any<'t>(terms: impl IntoIterator<Item = &'t QueryTerm>) -> String {
    let terms: Vec<String> = terms
        .into_iter()
        .map(|term| format!("{}:{}", term.column.as_str(), escape_fts_term(&term.term)))
        .collect();
    terms.join(" OR ")
}

/// Consume an overlong (> `MAX_TOKEN_CHARS`) dotted numeric run starting at `ds`, dropping all
/// pure-digit segments while keeping any letter-attached leading/trailing segments as normal words.
/// Returns `(next_rest, next_at)` relative to `run.start`.
fn consume_overlong_dotted_run(
    text: &str,
    run_start: usize,
    end: usize,
    rest: usize,
    ds: usize,
    add: &mut impl FnMut(Range<usize>),
) -> (usize, usize) {
    let bytes = text.as_bytes();
    // Only treat the first segment as letter-attached when preceded by a non-CJK alphanumeric
    // inside this run (at `ds == run_start`, any letter before `run_start` lies >= 1024 chars left
    // of `part.start` and cannot start a token inside `part`).
    let first_attached = ds > run_start
        && text
            .get(run_start..ds)
            .and_then(|prefix| prefix.chars().next_back())
            .is_some_and(is_non_cjk_alnum);
    let mut seg_start = ds;
    let mut seg_end = ds;
    loop {
        while seg_end < end && bytes.get(seg_end).is_some_and(u8::is_ascii_digit) {
            record_scan_steps(1);
            seg_end += 1;
        }
        if seg_end + 1 < end
            && bytes.get(seg_end) == Some(&b'.')
            && bytes.get(seg_end + 1).is_some_and(u8::is_ascii_digit)
        {
            record_scan_steps(2);
            if seg_start == ds {
                let flush_to = if first_attached { seg_end } else { ds };
                for_each_part(text, run_start + rest..flush_to, add);
            }
            seg_start = seg_end + 1;
            seg_end = seg_start;
            continue;
        }
        break;
    }
    let last_attached = seg_end < end
        && text
            .get(seg_end..end)
            .and_then(|tail| tail.chars().next())
            .is_some_and(is_non_cjk_alnum);
    let next_rest = if seg_start == ds {
        match (first_attached, last_attached) {
            (true, true) => rest,
            (true, false) => {
                for_each_part(text, run_start + rest..seg_end, add);
                seg_end - run_start
            }
            (false, true) => {
                for_each_part(text, run_start + rest..ds, add);
                seg_start - run_start
            }
            (false, false) => {
                for_each_part(text, run_start + rest..ds, add);
                seg_end - run_start
            }
        }
    } else if last_attached {
        seg_start - run_start
    } else {
        seg_end - run_start
    };
    (next_rest, seg_end - run_start)
}

/// Call `add` with each word in `run`: all of it, its version numbers, and what separators and
/// capital letters divide the rest into.
fn for_each_word(
    text: &str,
    run: Range<usize>,
    part: &Range<usize>,
    add: &mut impl FnMut(Range<usize>),
) {
    let word = text.get(run.clone()).unwrap_or("");
    let trimmed = word.trim_end_matches(['.', ':']);
    let end = run.start + trimmed.len();
    // Only look past `run.end` when the trimmed whole word actually lies inside `part`, so long
    // runs of dots or colons are not rescanned on every chunk.
    if run.start < end
        && run.start >= part.start
        && end <= part.end
        && !has_ident_after_trailing_punct(text.get(run.end..).unwrap_or(""))
    {
        add(run.start..end);
    }

    let bytes = text.as_bytes();
    let (mut rest, mut at) = (0, 0);
    while let Some(ch) = trimmed.get(at..).and_then(|s| s.chars().next()) {
        record_scan_steps(1);
        if !ch.is_ascii_digit() {
            at += ch.len_utf8();
            continue;
        }
        let ds = run.start + at;
        // `widen` already gives 2 * MAX_TOKEN_CHARS (1024) ident chars left of `part.start`. If
        // `run` started mid-dotted-run, either the visible suffix from `run.start` already exceeds
        // 512 chars (classified Overlong) or the whole dotted run ends >= 512 chars before
        // `part.start` and cannot affect any token inside `part`—so no leftward scan is needed.
        match probe_dotted_numeric_run(text, ds) {
            DottedNumericRun::Overlong => {
                (rest, at) = consume_overlong_dotted_run(text, run.start, end, rest, ds, add);
            }
            DottedNumericRun::Short {
                end: de,
                has_dot: false,
            } => {
                at = (de - run.start).min(trimmed.len());
            }
            DottedNumericRun::Short {
                end: de,
                has_dot: true,
            } => {
                let right_alnum = text
                    .get(de..)
                    .and_then(|tail| tail.chars().next())
                    .is_some_and(is_non_cjk_alnum);
                if right_alnum {
                    // Right boundary fails for every suffix of this dotted run too.
                    at = (de - run.start).min(trimmed.len());
                    continue;
                }
                let prev = text.get(..ds).and_then(|p| p.chars().next_back());
                let (ver_start, has_v) = if matches!(prev, Some('v' | 'V'))
                    && ds > run.start + rest
                    && !text
                        .get(..ds - 1)
                        .and_then(|p| p.chars().next_back())
                        .is_some_and(is_non_cjk_alnum)
                {
                    (ds - 1, true)
                } else if prev.is_some_and(is_non_cjk_alnum) {
                    // First segment is letter-attached (e.g. `a1.2.3`); advance only past its
                    // digits so the following segment (`2.3`) is still checked as a version.
                    let mut first_end = ds;
                    while first_end < end && bytes.get(first_end).is_some_and(u8::is_ascii_digit) {
                        record_scan_steps(1);
                        first_end += 1;
                    }
                    at = first_end - run.start;
                    continue;
                } else {
                    (ds, false)
                };
                for_each_part(text, run.start + rest..ver_start, add);
                add(ver_start..de);
                if has_v {
                    add(ds..de);
                }
                let next = (de - run.start).min(trimmed.len());
                rest = next;
                at = next;
            }
        }
    }
    for_each_part(text, run.start + rest..end, add);
}

fn has_ident_after_trailing_punct(tail: &str) -> bool {
    for ch in tail.chars() {
        record_scan_steps(1);
        if matches!(ch, '.' | ':') {
            continue;
        }
        return is_ident_char(ch);
    }
    false
}

fn is_non_cjk_alnum(ch: char) -> bool {
    !is_cjk(ch) && ch.is_alphanumeric()
}

enum DottedNumericRun {
    Short { end: usize, has_dot: bool },
    Overlong,
}

/// Probe a maximal `[0-9]+ ('.' [0-9]+)*` starting at `start`, stopping as soon as its length
/// exceeds `MAX_TOKEN_CHARS` so long dotted runs stay strictly linear during chunking.
fn probe_dotted_numeric_run(text: &str, start: usize) -> DottedNumericRun {
    let bytes = text.as_bytes();
    let mut p = start;
    let mut has_dot = false;
    loop {
        while bytes.get(p).is_some_and(u8::is_ascii_digit) {
            record_scan_steps(1);
            p += 1;
            if p - start > MAX_TOKEN_CHARS {
                return DottedNumericRun::Overlong;
            }
        }
        if bytes.get(p) == Some(&b'.') && bytes.get(p + 1).is_some_and(u8::is_ascii_digit) {
            record_scan_steps(2);
            has_dot = true;
            p += 2;
            if p - start > MAX_TOKEN_CHARS {
                return DottedNumericRun::Overlong;
            }
            continue;
        }
        return DottedNumericRun::Short { end: p, has_dot };
    }
}

fn for_each_part(text: &str, range: Range<usize>, add: &mut impl FnMut(Range<usize>)) {
    let separators = ['/', '@', ':', '#', '$', '_', '-', '.', '+'];
    let part = text.get(range.clone()).unwrap_or("");
    record_scan_steps(part.chars().count());
    let ends = part.match_indices(separators).map(|(at, _)| at);
    let mut start = range.start;
    for end in ends.chain([part.len()]).map(|at| range.start + at) {
        if start < end {
            add(start..end);
            for_each_camel_case_part(text, start..end, add);
        }
        start = end + 1;
    }
}

fn for_each_camel_case_part(text: &str, range: Range<usize>, add: &mut impl FnMut(Range<usize>)) {
    let mut start = range.start;
    let mut previous: Option<char> = None;
    let mut chars = text
        .get(range.clone())
        .unwrap_or("")
        .char_indices()
        .peekable();
    while let Some((at, ch)) = chars.next() {
        record_scan_steps(1);
        let starts_word = ch.is_uppercase()
            && previous.is_some_and(|previous| {
                previous.is_lowercase()
                    || previous.is_ascii_digit()
                    || (previous.is_uppercase()
                        && chars.peek().is_some_and(|(_, next)| next.is_lowercase()))
            });
        if starts_word {
            add(start..range.start + at);
            start = range.start + at;
        }
        previous = Some(ch);
    }
    if start > range.start {
        add(start..range.end);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Columns {
        bi: Vec<String>,
        uni: Vec<String>,
        ident: Vec<String>,
    }

    fn tokenize(text: &str) -> Columns {
        let tokens = super::tokenize(text);
        let terms_of = |column| {
            let tokens = tokens.iter().filter(|token| token.column == column);
            tokens.map(|token| token.term.clone()).collect()
        };
        Columns {
            bi: terms_of(FtsColumn::Bi),
            uni: terms_of(FtsColumn::Uni),
            ident: terms_of(FtsColumn::Ident),
        }
    }

    #[test]
    fn is_cjk_covers_ideograph_extensions_kana_and_hangul() {
        assert!(is_cjk('记')); // CJK Unified Ideographs
        assert!(is_cjk('\u{3400}')); // Extension A
        assert!(is_cjk('\u{20000}')); // Extension B
        assert!(is_cjk('\u{30000}')); // Extension G
        assert!(is_cjk('\u{F900}')); // Compatibility Ideographs
        assert!(is_cjk('あ')); // Hiragana
        assert!(is_cjk('カ')); // Katakana
        assert!(is_cjk('\u{1B000}')); // Kana Supplement
        assert!(!is_cjk('゠') && !is_cjk('・')); // Punctuation among the Katakana
        assert!(is_cjk('한')); // Hangul Syllable
        assert!(is_cjk('\u{1100}')); // Hangul Jamo
        assert!(!is_cjk('a'));
        assert!(!is_cjk('0'));
        assert!(!is_cjk('。')); // Punctuation breaks CJK runs
    }

    #[test]
    fn tokenizes_cjk_and_code_identifiers_and_versions() {
        let t = tokenize("死锁检测 camelCase snake_case kebab-case src/foo/bar.rs a::b 3.51.3");
        assert_eq!(t.bi, vec!["死锁", "锁检", "检测"]);
        assert_eq!(t.uni, vec!["死", "锁", "检", "测"]);

        assert!(t.ident.contains(&"camelcase".to_string()));
        assert!(t.ident.contains(&"camel".to_string()));
        assert!(t.ident.contains(&"case".to_string()));
        assert!(t.ident.contains(&"snake_case".to_string()));
        assert!(t.ident.contains(&"snake".to_string()));
        assert!(t.ident.contains(&"kebab-case".to_string()));
        assert!(t.ident.contains(&"kebab".to_string()));
        assert!(t.ident.contains(&"src/foo/bar.rs".to_string()));
        assert!(t.ident.contains(&"foo".to_string()));
        assert!(t.ident.contains(&"bar".to_string()));
        assert!(t.ident.contains(&"a::b".to_string()));
        assert!(t.ident.contains(&"3.51.3".to_string()));
        // Version number must NOT be shattered into "51"
        assert!(!t.ident.contains(&"51".to_string()));
    }

    #[test]
    fn m1_25_preserves_original_dotfile_dunder_and_absolute_path_identifiers() {
        let t = tokenize("/src/main.rs .env __init__ --dry-run 3.51.3.");
        assert!(t.ident.contains(&"/src/main.rs".to_string()));
        assert!(t.ident.contains(&"src".to_string()));
        assert!(t.ident.contains(&"main".to_string()));
        assert!(t.ident.contains(&"rs".to_string()));
        assert!(t.ident.contains(&".env".to_string()));
        assert!(t.ident.contains(&"env".to_string()));
        assert!(t.ident.contains(&"__init__".to_string()));
        assert!(t.ident.contains(&"init".to_string()));
        assert!(t.ident.contains(&"--dry-run".to_string()));
        assert!(t.ident.contains(&"3.51.3".to_string()));
    }

    #[test]
    fn builds_fts_query_using_uni_for_single_cjk_and_bi_for_multi_cjk() {
        let single = build_fts_query("锁").unwrap();
        assert_eq!(single.expression, r#"uni:"锁""#);

        let multi = build_fts_query("死锁检测").unwrap();
        assert_eq!(multi.expression, r#"bi:"死锁" OR bi:"锁检" OR bi:"检测""#);

        let mixed = build_fts_query("锁 死锁 3.51.3").unwrap();
        assert_eq!(
            mixed.expression,
            r#"uni:"锁" OR bi:"死锁" OR ident:"3.51.3""#
        );
    }

    #[test]
    fn fts_query_escapes_fts5_operators_and_syntax_injection() {
        let q = build_fts_query(r#"foo AND NOT bar* "hello" NEAR/3 bi:secret (a OR b)"#).unwrap();
        assert!(!q.expression.contains(" AND "));
        assert!(!q.expression.contains(" NOT "));
        assert!(!q.expression.contains(" NEAR"));
        assert!(!q.expression.contains('*'));
        assert!(q.expression.contains(r#"ident:"and""#));
        assert!(q.expression.contains(r#"ident:"not""#));
        assert!(q.expression.contains(r#"ident:"bi:secret""#));

        assert_eq!(escape_fts_term(r#"a"b"#), r#""a""b""#);
        assert!(build_fts_query("   ... !!!   ").is_none());
    }

    #[test]
    fn m1_97_preserves_whole_versions_inside_packages_paths_and_prereleases() {
        let pkg = tokenize("sqlite@3.51.3");
        assert!(pkg.ident.contains(&"sqlite@3.51.3".to_string()));
        assert!(pkg.ident.contains(&"sqlite".to_string()));
        assert!(pkg.ident.contains(&"3.51.3".to_string()));
        assert!(!pkg.ident.contains(&"3".to_string()));
        assert!(!pkg.ident.contains(&"51".to_string()));

        let path = tokenize("/lib/3.51.3/src");
        assert!(path.ident.contains(&"/lib/3.51.3/src".to_string()));
        assert!(path.ident.contains(&"lib".to_string()));
        assert!(path.ident.contains(&"3.51.3".to_string()));
        assert!(path.ident.contains(&"src".to_string()));
        assert!(!path.ident.contains(&"3".to_string()));
        assert!(!path.ident.contains(&"51".to_string()));

        let pre = tokenize("3.51.3-beta/src");
        assert!(pre.ident.contains(&"3.51.3-beta/src".to_string()));
        assert!(pre.ident.contains(&"3.51.3".to_string()));
        assert!(pre.ident.contains(&"beta".to_string()));
        assert!(pre.ident.contains(&"src".to_string()));
        assert!(!pre.ident.contains(&"3".to_string()));
        assert!(!pre.ident.contains(&"51".to_string()));

        // M1-159: File names and paths containing version + extension keep version whole.
        let zip = tokenize("/opt/kit-3.51.3.zip");
        assert!(zip.ident.contains(&"/opt/kit-3.51.3.zip".to_string()));
        assert!(zip.ident.contains(&"opt".to_string()));
        assert!(zip.ident.contains(&"kit".to_string()));
        assert!(zip.ident.contains(&"3.51.3".to_string()));
        assert!(zip.ident.contains(&"zip".to_string()));
        assert!(!zip.ident.contains(&"3".to_string()));
        assert!(!zip.ident.contains(&"51".to_string()));

        let tgz = tokenize("app-4.10.2.tgz");
        assert!(tgz.ident.contains(&"app-4.10.2.tgz".to_string()));
        assert!(tgz.ident.contains(&"app".to_string()));
        assert!(tgz.ident.contains(&"4.10.2".to_string()));
        assert!(tgz.ident.contains(&"tgz".to_string()));
        assert!(!tgz.ident.contains(&"4".to_string()));
        assert!(!tgz.ident.contains(&"10".to_string()));
        assert!(!tgz.ident.contains(&"2".to_string()));

        // M1-142: 256 KiB repeated `x-` finishes linearly within generous ceiling (M1-173).
        let _perf_guard = crate::PERF_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let start = std::time::Instant::now();
        let x_rep = tokenize(&"x-".repeat(131_072));
        assert_eq!(x_rep.ident, ["x"]);
        assert!(
            start.elapsed() < std::time::Duration::from_secs(10),
            "M1-142 256 KiB x- took {:?}",
            start.elapsed()
        );

        // D1: v-prefixed version emits bare numeric version, and `::` splits both sides.
        let v_ver = tokenize("v3.51.3");
        assert!(v_ver.ident.contains(&"v3.51.3".to_string()));
        assert!(v_ver.ident.contains(&"3.51.3".to_string()));

        let scoped = tokenize("a::b");
        assert!(scoped.ident.contains(&"a::b".to_string()));
        assert!(scoped.ident.contains(&"a".to_string()));
        assert!(scoped.ident.contains(&"b".to_string()));
    }

    #[test]
    fn m1_98_m1_106_and_d1_cjk_extensions_h_i_j_and_katakana_middle_dot() {
        // M1-98: Extension J (U+323B0..=U+33479)
        assert!(is_cjk('\u{323B0}'));
        assert!(is_cjk('\u{33479}'));
        assert!(!is_cjk('\u{3347A}'));
        let ext_j = tokenize("甲\u{323B0}乙");
        assert_eq!(ext_j.uni, vec!["甲", "\u{323B0}", "乙"]);
        assert_eq!(ext_j.bi, vec!["甲\u{323B0}", "\u{323B0}乙"]);
        assert_eq!(ext_j.ident, Vec::<String>::new());

        // D1: Extension I (U+2EBF0..=U+2EE5F) and Extension H (U+31350..=U+323AF) boundaries
        assert!(is_cjk('\u{2EBF0}'));
        assert!(is_cjk('\u{2EE5F}'));
        assert!(is_cjk('\u{31350}'));
        assert!(is_cjk('\u{323AF}'));

        // M1-106: Katakana middle dot U+30FB breaks CJK runs and does not enter uni/bi.
        assert!(!is_cjk('\u{30FB}'));
        let dot = tokenize("中文・测试");
        assert_eq!(dot.bi, vec!["中文", "测试"]);
        assert_eq!(dot.uni, vec!["中", "文", "测", "试"]);

        // E3: Halfwidth Katakana exact endpoints U+FF66..=U+FF9F (kills text mutation #9).
        assert!(!is_cjk('\u{FF65}'));
        assert!(is_cjk('\u{FF66}'));
        assert!(is_cjk('\u{FF9F}'));
        assert!(!is_cjk('\u{FFA0}'));
        let hw = tokenize("\u{FF66}\u{FF9F}");
        assert_eq!(hw.uni, vec!["\u{FF66}", "\u{FF9F}"]);
        assert_eq!(hw.bi, vec!["\u{FF66}\u{FF9F}"]);
    }

    #[test]
    fn m1_171_cjk_is_version_boundary_while_non_cjk_letter_is_not() {
        // Revised §3.6 (M1-171): CJK characters act as version boundaries (`3.51.3版`, `包3.51.3.zip`),
        // whereas non-CJK alphanumeric letters (`β`) do NOT.
        let zh_suffix = tokenize("kit-3.51.3版");
        assert!(zh_suffix.ident.contains(&"3.51.3".to_string()));
        assert!(!zh_suffix.ident.contains(&"51".to_string()));

        let zh_prefix = tokenize("包3.51.3.zip");
        assert!(zh_prefix.ident.contains(&"3.51.3".to_string()));
        assert!(zh_prefix.ident.contains(&"zip".to_string()));
        assert!(!zh_prefix.ident.contains(&"51".to_string()));

        let greek_suffix = tokenize("kit-3.51.3β");
        assert!(!greek_suffix.ident.contains(&"3.51.3".to_string()));
    }

    /// Texts that are mostly made of what is hard to cut: long words, versions and capitals.
    fn random_text(rng: &mut impl FnMut(usize) -> usize) -> String {
        let pieces = [
            "a", "B", "c", "D", "v", "V", "1", "23", ".", ".", "-", "_", "/", ":", "@", " ", "，",
            "死", "锁", "Σ", "ß", "İ", "é", "３", "\n", "😀",
        ];
        let mut text = String::new();
        for _ in 0..=rng(8) {
            let piece = pieces[rng(pieces.len())];
            let other = pieces[rng(pieces.len())];
            match rng(7) {
                0 => text.push_str(&format!("{piece}{other}").repeat(rng(700))),
                1 => text.push_str(&piece.repeat(rng(1_500))),
                2 => {
                    // Dotted numeric run of length 1..=3000, optionally prefixed/suffixed by letters.
                    let target = 1 + rng(3_000);
                    match rng(4) {
                        0 => text.push('v'),
                        1 => text.push('a'),
                        2 => text.push('V'),
                        _ => {}
                    }
                    let mut built = 0usize;
                    while built < target {
                        if built > 0 && built + 2 <= target && rng(3) != 0 {
                            text.push('.');
                            built += 1;
                        }
                        let seg = 1 + rng((target - built).min(400));
                        text.push_str(&"1".repeat(seg));
                        built += seg;
                    }
                    match rng(4) {
                        0 => text.push('x'),
                        1 => text.push('X'),
                        _ => {}
                    }
                }
                3 => {
                    // Boundary lengths around 510..=515 and 1020..=1030.
                    let target = if rng(2) == 0 {
                        510 + rng(6)
                    } else {
                        1_020 + rng(11)
                    };
                    if rng(2) == 0 {
                        text.push(if rng(2) == 0 { 'v' } else { 'a' });
                    }
                    let mut built = 0usize;
                    while built < target {
                        if built > 0 && built + 2 <= target && rng(2) == 0 {
                            text.push('.');
                            built += 1;
                        }
                        let seg = 1 + rng((target - built).min(200));
                        text.push_str(&"2".repeat(seg));
                        built += seg;
                    }
                    if rng(3) == 0 {
                        text.push(if rng(2) == 0 { 'x' } else { 'X' });
                    }
                }
                4 => {
                    // Dotted run with an embedded long digit segment in the middle.
                    let mid = 100 + rng(1_200);
                    if rng(2) == 0 {
                        text.push('a');
                    }
                    text.push_str("1.");
                    text.push_str(&"9".repeat(mid));
                    text.push_str(".3");
                    if rng(2) == 0 {
                        text.push('Z');
                    }
                }
                _ => (0..rng(60)).for_each(|_| text.push_str(pieces[rng(pieces.len())])),
            }
        }
        text
    }

    /// Everything in the whole of `text` that may be a token.
    fn all_tokens(text: &str) -> Vec<(Range<usize>, Token)> {
        let mut tokens = Vec::new();
        let whole = 0..text.len();
        for (script, run) in runs(text, whole.clone()) {
            for_each_token(text, script, run.clone(), &whole, |column, bytes| {
                if let Some(term) = term_of(&text[bytes.clone()]) {
                    let token = Token {
                        column,
                        term,
                        bytes,
                    };
                    tokens.push((run.clone(), token));
                }
            });
        }
        tokens
    }

    fn xorshift(mut state: u64) -> impl FnMut(usize) -> usize {
        move |below| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            usize::try_from(state % below.max(1) as u64).unwrap()
        }
    }

    #[test]
    fn a_part_of_a_text_has_the_tokens_that_the_whole_text_has_there() {
        let mut rng = xorshift(0x5117_BED1);
        for _ in 0..300 {
            let text = random_text(&mut rng);
            let all = all_tokens(&text);
            let places: Vec<usize> = text.char_indices().map(|(at, _)| at).collect();
            for _ in 0..10 {
                let start = places.get(rng(places.len())).copied().unwrap_or(0);
                let end = places.get(rng(places.len())).copied().unwrap_or(0);
                let part = start.min(end)..start.max(end);
                let mut seen = HashSet::new();
                let expected: Vec<Token> = all
                    .iter()
                    .filter(|(_, token)| {
                        token.bytes.start >= part.start && token.bytes.end <= part.end
                    })
                    .filter(|(run, token)| {
                        token.column != FtsColumn::Ident
                            || seen.insert((run.start, token.term.clone()))
                    })
                    .map(|(_, token)| token.clone())
                    .collect();
                assert_eq!(
                    tokenize_part(&text, part.clone()),
                    expected,
                    "{part:?} {text:?}"
                );
            }
        }
    }

    #[test]
    fn every_token_is_within_a_chunk() {
        let mut rng = xorshift(0xC4_0A7C);
        for _ in 0..500 {
            let text = random_text(&mut rng);
            let chunks = crate::chunk::chunk_text(&text);
            for (_, token) in all_tokens(&text) {
                let has_token = |chunk: &crate::chunk::TextChunk| {
                    chunk.bytes.start <= token.bytes.start && token.bytes.end <= chunk.bytes.end
                };
                assert!(chunks.iter().any(has_token), "{token:?} {text:?}");
            }
            for pair in chunks.windows(2) {
                let overlap = pair[0].char_end - pair[1].char_start;
                assert!(
                    (120..=MAX_TOKEN_CHARS).contains(&overlap),
                    "{overlap} {text:?}"
                );
            }
            let whole_terms: HashSet<(FtsColumn, String)> = super::tokenize(&text)
                .into_iter()
                .map(|t| (t.column, t.term))
                .collect();
            let chunk_terms: HashSet<(FtsColumn, String)> = chunks
                .iter()
                .flat_map(|chunk| tokenize_part(&text, chunk.bytes.clone()))
                .map(|t| (t.column, t.term))
                .collect();
            assert_eq!(chunk_terms, whole_terms);
        }
    }

    #[test]
    fn a_cut_word_does_not_make_a_shorter_one() {
        let terms = |text: &str, part: Range<usize>| -> Vec<String> {
            let tokens = tokenize_part(text, part).into_iter();
            tokens.map(|token| token.term).collect()
        };
        assert_eq!(terms("the catalog", 0..7), ["the"]);
        assert_eq!(terms("the catalog", 7..11), Vec::<String>::new());
        assert_eq!(terms("the catalog", 4..11), ["catalog"]);
        assert_eq!(terms("kit-3.51.3.zip", 0..8), ["kit"]);
        assert_eq!(terms("kit-3.51.3.zip", 6..14), ["zip"]);
        assert_eq!(terms("getCatalogEntry", 0..6), ["get"]);
        assert_eq!(terms("getCatalogEntry", 1..10), ["catalog"]);
        assert_eq!(start_of_split_token("the catalog", 7), 4);
        assert_eq!(start_of_split_token("the catalog", 4), 4);
        assert_eq!(start_of_split_token("the catalog", 11), 11);
        assert_eq!(start_of_split_token("测试案例", 6), 6);
    }

    #[test]
    fn e4_large_input_tokenizer_performance_within_generous_ceiling() {
        use std::time::{Duration, Instant};
        let _perf_guard = crate::PERF_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let ceiling = Duration::from_secs(10);

        // 1 MiB repeated `x-` (M1-142 at 4x scale).
        let x_1m = "x-".repeat(524_288);
        let t0 = Instant::now();
        let tx = tokenize(&x_1m);
        assert_eq!(tx.ident, ["x"]);
        assert!(t0.elapsed() < ceiling, "1 MiB x- took {:?}", t0.elapsed());

        // 256 KiB repeated `1.` ending in `a` (verifies rejected numeric runs advance linearly).
        let mut num_256k = "1.".repeat(131_072);
        num_256k.push('a');
        let t1 = Instant::now();
        let _ = tokenize(&num_256k);
        assert!(
            t1.elapsed() < ceiling,
            "256 KiB 1.a took {:?}",
            t1.elapsed()
        );
    }

    #[test]
    fn final_sigma_folds_to_sigma_context_independently() {
        assert_eq!(tokenize("ΟΣ").ident, vec!["οσ"]);
        assert_eq!(tokenize("ος").ident, vec!["οσ"]);
        assert_eq!(tokenize("οσ").ident, vec!["οσ"]);
        assert_eq!(tokenize("Σ").ident, vec!["σ"]);
        assert_eq!(tokenize("ς").ident, vec!["σ"]);
        assert_eq!(tokenize("ΟΣ-foo").ident, vec!["οσ-foo", "οσ", "foo"]);
        assert_eq!(tokenize("ος-foo").ident, vec!["οσ-foo", "οσ", "foo"]);
        // Special casing characters keep per-character lowercasing without breaking tokenization.
        assert_eq!(tokenize("İ").ident, vec!["i\u{0307}"]);
        assert_eq!(tokenize("ẞ").ident, vec!["ß"]);
        assert_eq!(tokenize("ﬁ").ident, vec!["ﬁ"]);
    }

    #[test]
    fn long_punctuation_run_does_not_fabricate_whole_word_in_part() {
        for punct in ['.', ':'] {
            let text = format!("cat-dog{}bird", punct.to_string().repeat(3_000));
            let whole = super::tokenize(&text);
            let whole_terms: HashSet<(FtsColumn, String)> =
                whole.iter().map(|t| (t.column, t.term.clone())).collect();
            assert!(!whole_terms.contains(&(FtsColumn::Ident, "cat-dog".into())));

            let chunk_terms: HashSet<(FtsColumn, String)> = crate::chunk::chunk_text(&text)
                .into_iter()
                .flat_map(|chunk| tokenize_part(&text, chunk.bytes))
                .map(|t| (t.column, t.term))
                .collect();
            assert_eq!(chunk_terms, whole_terms, "punct={punct:?}");

            // Without a following identifier, trimming the trailing punctuation IS valid in whole text.
            let trailing = format!("cat-dog{}", punct.to_string().repeat(3_000));
            let whole_trailing: HashSet<(FtsColumn, String)> = super::tokenize(&trailing)
                .into_iter()
                .map(|t| (t.column, t.term))
                .collect();
            assert!(whole_trailing.contains(&(FtsColumn::Ident, "cat-dog".into())));
            let chunk_trailing: HashSet<(FtsColumn, String)> = crate::chunk::chunk_text(&trailing)
                .into_iter()
                .flat_map(|chunk| tokenize_part(&trailing, chunk.bytes))
                .map(|t| (t.column, t.term))
                .collect();
            assert_eq!(chunk_trailing, whole_trailing, "trailing punct={punct:?}");
        }

        // Long digit and version runs cut by chunk windows must match whole-text tokenization.
        for text in [
            format!("a{}.2", "1".repeat(2_000)),
            format!("a{}.2.3", "1".repeat(2_000)),
            format!("v{}1a", "1.".repeat(1_500)),
            format!("v{}1", "1.".repeat(1_500)),
        ] {
            let whole_terms: HashSet<(FtsColumn, String)> = super::tokenize(&text)
                .into_iter()
                .map(|t| (t.column, t.term))
                .collect();
            let chunk_terms: HashSet<(FtsColumn, String)> = crate::chunk::chunk_text(&text)
                .into_iter()
                .flat_map(|chunk| tokenize_part(&text, chunk.bytes))
                .map(|t| (t.column, t.term))
                .collect();
            assert_eq!(chunk_terms, whole_terms);
        }
    }

    fn stress_text_with_long_runs_and_versions(rng: &mut impl FnMut(usize) -> usize) -> String {
        let repeat_units = [".", ":", "-", "1", "a", "B", "死"];
        let small_pieces = [
            "cat-dog", "v1.2.3", "3.51.3", "a", "B", "v", "1", ".", ":", "-", "/", " ", "死锁",
            "\n",
        ];
        let mut text = String::new();
        for _ in 0..=rng(6) {
            match rng(8) {
                0 => {
                    let unit = repeat_units[rng(repeat_units.len())];
                    text.push_str(&unit.repeat(1 + rng(3_000)));
                }
                1 => {
                    let segments = 1 + rng(1_500);
                    match rng(4) {
                        0 => text.push('v'),
                        1 => text.push('a'),
                        2 => text.push('V'),
                        _ => {}
                    }
                    text.push_str(&"1.".repeat(segments));
                    match rng(4) {
                        0 => text.push_str("2a"),
                        1 => text.push_str("2X"),
                        _ => text.push('2'),
                    }
                }
                2 => {
                    let digits = 1 + rng(2_500);
                    match rng(3) {
                        0 => text.push('v'),
                        1 => text.push('a'),
                        _ => {}
                    }
                    text.push_str(&"9".repeat(digits));
                    text.push_str(".5");
                    if rng(3) == 0 {
                        text.push('x');
                    }
                }
                3 => {
                    // Dotted runs whose exact length lands near the 510..=515 and 1020..=1030
                    // boundaries, with optional leading/trailing letters or `v` prefix.
                    let target_len = if rng(2) == 0 {
                        510 + rng(6)
                    } else {
                        1_020 + rng(11)
                    };
                    match rng(4) {
                        0 => text.push('v'),
                        1 => text.push('a'),
                        2 => text.push_str("foo"),
                        _ => {}
                    }
                    let mut built = 0usize;
                    while built < target_len {
                        if built > 0 && built + 2 <= target_len && rng(3) == 0 {
                            text.push('.');
                            built += 1;
                        }
                        let rem = target_len - built;
                        let seg = 1 + rng(rem.min(300));
                        text.push_str(&"1".repeat(seg));
                        built += seg;
                    }
                    match rng(4) {
                        0 => text.push('x'),
                        1 => text.push('X'),
                        2 => text.push_str(".2.3"),
                        _ => {}
                    }
                }
                4 => {
                    // Dotted run with an embedded long numeric segment in the middle.
                    let mid = 100 + rng(1_200);
                    if rng(2) == 0 {
                        text.push('a');
                    }
                    text.push_str("1.2.");
                    text.push_str(&"8".repeat(mid));
                    text.push_str(".3.4");
                    if rng(2) == 0 {
                        text.push('Z');
                    }
                }
                5 => {
                    let sep = if rng(2) == 0 { "." } else { ":" };
                    text.push_str(small_pieces[rng(3)]);
                    text.push_str(&sep.repeat(1 + rng(3_000)));
                    text.push_str(small_pieces[rng(3)]);
                }
                _ => {
                    for _ in 0..=rng(8) {
                        text.push_str(small_pieces[rng(small_pieces.len())]);
                    }
                }
            }
        }
        text
    }

    #[test]
    fn part_tokens_match_whole_text_with_long_runs_and_versions() {
        let mut rng = xorshift(0x5117_BEEF_CAFE);

        for _ in 0..150 {
            let text = stress_text_with_long_runs_and_versions(&mut rng);
            let all = all_tokens(&text);
            let places: Vec<usize> = text.char_indices().map(|(at, _)| at).collect();
            let mut parts: Vec<Range<usize>> = crate::chunk::chunk_text(&text)
                .into_iter()
                .map(|c| c.bytes)
                .collect();
            for _ in 0..6 {
                let start = places.get(rng(places.len())).copied().unwrap_or(0);
                let end = places.get(rng(places.len())).copied().unwrap_or(0);
                parts.push(start.min(end)..start.max(end));
            }
            for part in parts {
                let expected: HashSet<(FtsColumn, String)> = all
                    .iter()
                    .filter(|(_, token)| {
                        token.bytes.start >= part.start && token.bytes.end <= part.end
                    })
                    .map(|(_, token)| (token.column, token.term.clone()))
                    .collect();
                let actual: HashSet<(FtsColumn, String)> = tokenize_part(&text, part.clone())
                    .into_iter()
                    .map(|token| (token.column, token.term))
                    .collect();
                assert_eq!(actual, expected, "part={part:?}");
            }
        }
    }

    #[test]
    fn one_mib_of_dots_chunks_and_tokenizes_linearly() {
        use std::time::{Duration, Instant};
        let _perf_guard = crate::PERF_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let ceiling = Duration::from_secs(5);

        let dots = ".".repeat(1_048_576);
        let t0 = Instant::now();
        let chunks = crate::chunk::chunk_text(&dots);
        let count: usize = chunks
            .iter()
            .map(|chunk| tokenize_part(&dots, chunk.bytes.clone()).len())
            .sum();
        assert_eq!(count, 0);
        assert!(
            t0.elapsed() < ceiling,
            "1 MiB dots chunk+tokenize took {:?}",
            t0.elapsed()
        );

        let prefixed = format!("a{}", ".".repeat(1_048_576));
        let t1 = Instant::now();
        let chunks = crate::chunk::chunk_text(&prefixed);
        let terms: HashSet<String> = chunks
            .iter()
            .flat_map(|chunk| tokenize_part(&prefixed, chunk.bytes.clone()))
            .map(|t| t.term)
            .collect();
        assert_eq!(terms, HashSet::from(["a".to_string()]));
        assert!(
            t1.elapsed() < ceiling,
            "1 MiB a+dots chunk+tokenize took {:?}",
            t1.elapsed()
        );
    }

    #[test]
    fn overlong_versions_do_not_shatter_and_respect_512_char_boundary() {
        let chunk_terms = |text: &str| -> HashSet<String> {
            crate::chunk::chunk_text(text)
                .into_iter()
                .flat_map(|chunk| tokenize_part(text, chunk.bytes))
                .map(|t| t.term)
                .collect()
        };
        let whole_terms = |text: &str| -> HashSet<String> {
            super::tokenize(text).into_iter().map(|t| t.term).collect()
        };

        // 514-char `v1.1...1`: dotted run is 513 chars (> 512), so pure-digit segments ("1") are
        // dropped while the letter-attached first segment ("v1") is kept as an ordinary word.
        let dotted_514 = format!("v{}1", "1.".repeat(256));
        assert_eq!(dotted_514.len(), 514);
        assert_eq!(whole_terms(&dotted_514), HashSet::from(["v1".to_string()]));
        assert_eq!(chunk_terms(&dotted_514), whole_terms(&dotted_514));

        // 513-char bare `1.1...1`: all segments are pure digits -> dropped completely.
        let bare_dotted_513 = format!("{}1", "1.".repeat(256));
        assert_eq!(bare_dotted_513.len(), 513);
        assert!(whole_terms(&bare_dotted_513).is_empty());
        assert_eq!(chunk_terms(&bare_dotted_513), whole_terms(&bare_dotted_513));

        // 513-char v-prefixed version whose dotted run is 512 chars: keeps bare form only.
        let bare_512 = format!("{}.5", "1".repeat(510));
        let v_513 = format!("v{bare_512}");
        assert_eq!(bare_512.len(), 512);
        assert_eq!(v_513.len(), 513);
        assert_eq!(whole_terms(&v_513), HashSet::from([bare_512.clone()]));
        assert_eq!(chunk_terms(&v_513), whole_terms(&v_513));

        // Boundaries at 511, 512, 513, and 1025 chars (both bare and v-prefixed, plus surrounding text).
        for total_len in [511usize, 512, 513, 1025] {
            let bare = format!("{}.5", "1".repeat(total_len - 2));
            assert_eq!(bare.len(), total_len);
            let expected_bare: HashSet<String> = if total_len <= MAX_TOKEN_CHARS {
                HashSet::from([bare.clone()])
            } else {
                HashSet::new()
            };
            assert_eq!(whole_terms(&bare), expected_bare, "bare len={total_len}");
            assert_eq!(
                chunk_terms(&bare),
                expected_bare,
                "bare chunk len={total_len}"
            );

            let v_bare = format!("{}.5", "1".repeat(total_len - 3));
            let v_ver = format!("v{v_bare}");
            assert_eq!(v_ver.len(), total_len);
            let mut expected_v = HashSet::new();
            if v_bare.len() <= MAX_TOKEN_CHARS {
                if v_ver.len() <= MAX_TOKEN_CHARS {
                    expected_v.insert(v_ver.clone());
                }
                expected_v.insert(v_bare.clone());
            } else {
                // Dotted run > 512: first segment `v111...` is an ordinary word if <= 512 chars.
                let first_seg = format!("v{}", "1".repeat(total_len - 5));
                if first_seg.len() <= MAX_TOKEN_CHARS {
                    expected_v.insert(first_seg);
                }
            }
            assert_eq!(whole_terms(&v_ver), expected_v, "v len={total_len}");
            assert_eq!(chunk_terms(&v_ver), expected_v, "v chunk len={total_len}");

            // Embedded across a chunk boundary to confirm chunking matches whole-text tokenization.
            let padded = format!("{}prefix-{v_ver}-suffix", "w ".repeat(550));
            assert_eq!(
                chunk_terms(&padded),
                whole_terms(&padded),
                "padded v len={total_len}"
            );
        }
    }

    #[test]
    fn dotted_numeric_run_hardcoded_examples() {
        assert_eq!(INDEX_TOKENIZER_VERSION, 7);

        let terms = |text: &str| -> Vec<String> {
            let mut out: Vec<String> = super::tokenize(text).into_iter().map(|t| t.term).collect();
            out.sort();
            out
        };
        let chunk_terms = |text: &str| -> Vec<String> {
            let mut set = std::collections::BTreeSet::new();
            for chunk in crate::chunk::chunk_text(text) {
                for tok in tokenize_part(text, chunk.bytes) {
                    set.insert(tok.term);
                }
            }
            set.into_iter().collect()
        };

        let bare_512 = format!("{}.5", "1".repeat(510));
        let v_513_bare_512 = format!("v{bare_512}");
        assert_eq!(terms(&v_513_bare_512), vec![bare_512.clone()]);
        assert_eq!(chunk_terms(&v_513_bare_512), vec![bare_512]);

        let v_511_seg = format!("v{}", "1".repeat(511));
        let v_514_dot5 = format!("{v_511_seg}.5");
        assert_eq!(terms(&v_514_dot5), vec![v_511_seg.clone()]);
        assert_eq!(chunk_terms(&v_514_dot5), vec![v_511_seg]);

        let v_515_dot5 = format!("v{}.5", "1".repeat(512));
        assert_eq!(terms(&v_515_dot5), Vec::<String>::new());
        assert_eq!(chunk_terms(&v_515_dot5), Vec::<String>::new());

        let v_dotted_514 = format!("v{}1", "1.".repeat(256));
        assert_eq!(terms(&v_dotted_514), vec!["v1".to_string()]);
        assert_eq!(chunk_terms(&v_dotted_514), vec!["v1".to_string()]);

        let bare_dotted_513 = format!("{}1", "1.".repeat(256));
        assert_eq!(terms(&bare_dotted_513), Vec::<String>::new());
        assert_eq!(chunk_terms(&bare_dotted_513), Vec::<String>::new());

        let a_to_x_513 = format!("a1.{}3x", "2.".repeat(255));
        assert_eq!(terms(&a_to_x_513), vec!["3x".to_string(), "a1".to_string()]);
        assert_eq!(
            chunk_terms(&a_to_x_513),
            vec!["3x".to_string(), "a1".to_string()]
        );

        let a_to_upper_x_513 = format!("a1.{}3X", "2.".repeat(255));
        assert_eq!(
            terms(&a_to_upper_x_513),
            vec![
                "3".to_string(),
                "3x".to_string(),
                "a1".to_string(),
                "x".to_string()
            ]
        );
        assert_eq!(
            chunk_terms(&a_to_upper_x_513),
            vec![
                "3".to_string(),
                "3x".to_string(),
                "a1".to_string(),
                "x".to_string()
            ]
        );

        let a_508_ver = format!("a{}.2.3", "1".repeat(508));
        assert_eq!(
            terms(&a_508_ver),
            vec!["2.3".to_string(), format!("a{}", "1".repeat(508))]
        );
        let a_509_overlong = format!("a{}.2.3", "1".repeat(509));
        assert_eq!(
            terms(&a_509_overlong),
            vec![format!("a{}", "1".repeat(509))]
        );

        let digits_512 = "9".repeat(512);
        assert_eq!(terms(&digits_512), vec![digits_512]);
        let digits_513 = "9".repeat(513);
        assert_eq!(terms(&digits_513), Vec::<String>::new());

        let single_seg_upper_513 = format!("a{}X", "1".repeat(513));
        assert_eq!(terms(&single_seg_upper_513), vec!["x".to_string()]);
        assert_eq!(chunk_terms(&single_seg_upper_513), vec!["x".to_string()]);
    }

    #[test]
    fn chunk_and_tokenize_scan_count_scales_linearly_across_adversarial_inputs() {
        type InputBuilder = Box<dyn Fn(usize) -> String>;
        const MAX_STEPS_PER_BYTE: usize = 40;

        fn make_repeated(unit: &str, target_bytes: usize) -> String {
            let reps = target_bytes.div_ceil(unit.len());
            let mut s = unit.repeat(reps);
            while s.len() > target_bytes {
                s.pop();
            }
            s
        }

        fn make_dotted_segments(seg_len: usize, target_bytes: usize) -> String {
            let unit = format!("{}.", "1".repeat(seg_len));
            let mut s = make_repeated(&unit, target_bytes);
            if s.ends_with('.') {
                s.pop();
                s.push('1');
            }
            s
        }

        let small_n = 128 * 1024;
        let large_n = 1024 * 1024;
        let cases: Vec<(&str, InputBuilder)> = vec![
            (
                "v_dotted",
                Box::new(|n| format!("v{}1", "1.".repeat((n.saturating_sub(2)) / 2))),
            ),
            (
                "a_dotted_x",
                Box::new(|n| format!("a{}1x", "1.".repeat((n.saturating_sub(3)) / 2))),
            ),
            ("all_digits", Box::new(|n| "7".repeat(n))),
            ("all_dots", Box::new(|n| ".".repeat(n))),
            ("digits_and_cjk", Box::new(|n| make_repeated("12345汉", n))),
            ("seg_511", Box::new(|n| make_dotted_segments(511, n))),
            ("seg_512", Box::new(|n| make_dotted_segments(512, n))),
            ("seg_513", Box::new(|n| make_dotted_segments(513, n))),
            ("long_letters", Box::new(|n| "a".repeat(n))),
        ];

        for (label, make_input) in cases {
            let measure = |n: usize| -> (u128, u128) {
                let text = make_input(n);
                reset_scan_steps();
                let chunks = crate::chunk::chunk_text(&text);
                for chunk in chunks {
                    let _ = tokenize_part(&text, chunk.bytes);
                }
                let steps = scan_steps();
                let len = text.len();
                assert!(
                    steps <= MAX_STEPS_PER_BYTE * len,
                    "{label} (len={len}): {steps} steps exceeded {MAX_STEPS_PER_BYTE} * {len}"
                );
                (steps as u128, len as u128)
            };
            let (steps_small, len_small) = measure(small_n);
            let (steps_large, len_large) = measure(large_n);
            let lhs = steps_large * len_small;
            let rhs = steps_small * len_large;
            let diff = lhs.abs_diff(rhs);
            let denom = lhs.max(rhs);
            assert!(
                diff * 10 <= denom,
                "{label}: per-byte scan rate drifted >10% (128KiB={steps_small}/{len_small}, 1MiB={steps_large}/{len_large})"
            );
        }
    }

    #[test]
    fn long_word_followed_by_small_words_tokenizes_linearly() {
        const MAX_STEPS_PER_BYTE: usize = 40;
        let _perf_guard = crate::PERF_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let build = |segments: usize| -> String {
            let mut s = String::with_capacity(segments * 16);
            for i in 0..segments {
                use std::fmt::Write;
                let _ = write!(&mut s, "w{i:06}_");
            }
            for _ in 0..(4 * segments) {
                s.push_str(" z");
            }
            s
        };

        let measure = |segments: usize| -> (u128, u128) {
            let text = build(segments);
            reset_scan_steps();
            let tokens = super::tokenize(&text);
            let steps = scan_steps();
            let len = text.len();
            assert_eq!(tokens.len(), 5 * segments);
            assert!(
                steps <= MAX_STEPS_PER_BYTE * len,
                "segments={segments} (len={len}): {steps} steps exceeded {MAX_STEPS_PER_BYTE} * {len}"
            );
            (steps as u128, len as u128)
        };

        // 8_192 segments = 128 KiB; 65_536 segments = 1 MiB.
        let (steps_small, len_small) = measure(8_192);
        let (steps_large, len_large) = measure(65_536);
        let lhs = steps_large * len_small;
        let rhs = steps_small * len_large;
        let diff = lhs.abs_diff(rhs);
        let denom = lhs.max(rhs);
        assert!(
            diff * 10 <= denom,
            "per-byte scan rate drifted >10% (128KiB={steps_small}/{len_small}, 1MiB={steps_large}/{len_large})"
        );
    }

    #[test]
    fn tokenize_matches_naive_reference_on_random_texts() {
        assert_eq!(INDEX_TOKENIZER_VERSION, 7);

        // Straightforward reference implementation: fresh HashSet per run.
        let naive_tokenize_part = |text: &str, part: Range<usize>| -> Vec<Token> {
            let mut tokens = Vec::new();
            for (script, run) in runs(text, widen(text, &part, 2 * MAX_TOKEN_CHARS)) {
                let mut seen = HashSet::new();
                for_each_token(text, script, run, &part, |column, bytes| {
                    if bytes.start < part.start || bytes.end > part.end {
                        return;
                    }
                    let Some(term) = term_of(text.get(bytes.clone()).unwrap_or("")) else {
                        return;
                    };
                    if script == Script::Cjk || seen.insert(term.clone()) {
                        tokens.push(Token {
                            column,
                            term,
                            bytes,
                        });
                    }
                });
            }
            tokens
        };

        let mut rng = xorshift(0x5117_3838);
        for _ in 0..200 {
            let text = random_text(&mut rng);
            assert_eq!(
                super::tokenize(&text),
                naive_tokenize_part(&text, 0..text.len())
            );
            for chunk in crate::chunk::chunk_text(&text) {
                assert_eq!(
                    tokenize_part(&text, chunk.bytes.clone()),
                    naive_tokenize_part(&text, chunk.bytes)
                );
            }
        }
    }

    #[test]
    fn tokenize_part_in_bounds_handles_touching_boundaries_without_separator() {
        let terms_of = |text: &str,
                        bounds: Range<usize>,
                        part: Range<usize>|
         -> Vec<(FtsColumn, String, String)> {
            tokenize_part_in_bounds(text, bounds, part)
                .into_iter()
                .map(|t| (t.column, t.term, text[t.bytes].to_string()))
                .collect()
        };

        // English directly touching removed T3 on left, right, and middle.
        let left = "T3prefixhello";
        assert_eq!(
            terms_of(left, 8..13, 8..13),
            vec![(FtsColumn::Ident, "hello".into(), "hello".into())]
        );
        let right = "helloT3suffix";
        assert_eq!(
            terms_of(right, 0..5, 0..5),
            vec![(FtsColumn::Ident, "hello".into(), "hello".into())]
        );
        let mid = "fooT3midbar";
        assert_eq!(
            terms_of(mid, 0..3, 0..3),
            vec![(FtsColumn::Ident, "foo".into(), "foo".into())]
        );
        assert_eq!(
            terms_of(mid, 8..11, 8..11),
            vec![(FtsColumn::Ident, "bar".into(), "bar".into())]
        );

        // CJK directly touching removed T3 on both sides: no cross-boundary bigram, kept bigrams intact.
        let cjk = "说明死锁检测尾注";
        let start = "说明".len();
        let end = start + "死锁检测".len();
        let cjk_toks = terms_of(cjk, start..end, start..end);
        let cjk_bi: Vec<&str> = cjk_toks
            .iter()
            .filter(|(c, _, _)| *c == FtsColumn::Bi)
            .map(|(_, t, _)| t.as_str())
            .collect();
        let cjk_uni: Vec<&str> = cjk_toks
            .iter()
            .filter(|(c, _, _)| *c == FtsColumn::Uni)
            .map(|(_, t, _)| t.as_str())
            .collect();
        assert_eq!(cjk_bi, vec!["死锁", "锁检", "检测"]);
        assert_eq!(cjk_uni, vec!["死", "锁", "检", "测"]);

        // Identifiers, versions, paths, and trailing punctuation directly touching removed T3.
        let ident = "T3foo_bar";
        let ident_terms: Vec<String> =
            tokenize_part_in_bounds(ident, 2..ident.len(), 2..ident.len())
                .into_iter()
                .map(|t| t.term)
                .collect();
        assert!(ident_terms.contains(&"foo_bar".to_string()));
        assert!(ident_terms.contains(&"foo".to_string()));
        assert!(ident_terms.contains(&"bar".to_string()));
        assert!(!ident_terms.iter().any(|t| t.contains("t3")));

        let under = "T3_foo";
        let under_terms: Vec<String> =
            tokenize_part_in_bounds(under, 2..under.len(), 2..under.len())
                .into_iter()
                .map(|t| t.term)
                .collect();
        assert!(under_terms.contains(&"_foo".to_string()));
        assert!(under_terms.contains(&"foo".to_string()));

        let ver_left = "a3.51.3";
        let ver_left_terms: Vec<String> =
            tokenize_part_in_bounds(ver_left, 1..ver_left.len(), 1..ver_left.len())
                .into_iter()
                .map(|t| t.term)
                .collect();
        assert_eq!(ver_left_terms, vec!["3.51.3".to_string()]);

        let ver_right = "3.51.3x";
        let ver_right_terms: Vec<String> = tokenize_part_in_bounds(ver_right, 0..6, 0..6)
            .into_iter()
            .map(|t| t.term)
            .collect();
        assert_eq!(ver_right_terms, vec!["3.51.3".to_string()]);

        let trail_dots = "cat-dog...bird";
        let trail_terms: Vec<String> = tokenize_part_in_bounds(trail_dots, 0..10, 0..10)
            .into_iter()
            .map(|t| t.term)
            .collect();
        assert!(trail_terms.contains(&"cat-dog".to_string()));

        // Internal chunk cut inside `bounds` still suppresses fabricated partial words while
        // preserving words that touch the outer `bounds` edge.
        let seg_cut = "T3prefixalpha catalog";
        // bounds = 8..21 ("alpha catalog"), part = 8..17 ("alpha cat") -> keeps "alpha", drops "cat".
        let cut_terms: Vec<String> = tokenize_part_in_bounds(seg_cut, 8..21, 8..17)
            .into_iter()
            .map(|t| t.term)
            .collect();
        assert_eq!(cut_terms, vec!["alpha".to_string()]);
    }

    #[test]
    fn chunk_text_without_and_tokenize_in_bounds_scan_count_scales_linearly() {
        const MAX_STEPS_PER_BYTE: usize = 50;
        let _perf_guard = crate::PERF_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let build = |n: usize| -> (String, Vec<Range<usize>>) {
            let t3_len = 200;
            let body_len = n.saturating_sub(t3_len * 2);
            let mut s = String::with_capacity(n);
            s.push_str(&"T".repeat(t3_len));
            for i in 0..body_len / 8 {
                if i % 2 == 0 {
                    s.push_str("abc_def ");
                } else {
                    s.push_str("1.2.3.4 ");
                }
            }
            let mid_end = s.chars().count();
            s.push_str(&"Z".repeat(t3_len));
            let total = s.chars().count();
            (s, vec![0..t3_len, mid_end..total])
        };

        let measure = |n: usize| -> (u128, u128) {
            let (text, removed) = build(n);
            let mut char_bytes: Vec<usize> = text.char_indices().map(|(b, _)| b).collect();
            char_bytes.push(text.len());
            let total_chars = char_bytes.len() - 1;
            reset_scan_steps();
            let chunks = crate::chunk::chunk_text_without(&text, &removed);
            for chunk in chunks {
                let seg = crate::chunk::kept_segment_for(
                    &removed,
                    total_chars,
                    &(chunk.char_start..chunk.char_end),
                )
                .unwrap();
                let bounds = char_bytes[seg.start]..char_bytes[seg.end];
                let _ = tokenize_part_in_bounds(&text, bounds, chunk.bytes);
            }
            let steps = scan_steps();
            let len = text.len();
            assert!(
                steps <= MAX_STEPS_PER_BYTE * len,
                "len={len}: {steps} steps exceeded {MAX_STEPS_PER_BYTE} * {len}"
            );
            (steps as u128, len as u128)
        };

        let (steps_small, len_small) = measure(128 * 1024);
        let (steps_large, len_large) = measure(1024 * 1024);
        let lhs = steps_large * len_small;
        let rhs = steps_small * len_large;
        let diff = lhs.abs_diff(rhs);
        let denom = lhs.max(rhs);
        assert!(
            diff * 10 <= denom,
            "per-byte scan rate drifted >10% (128KiB={steps_small}/{len_small}, 1MiB={steps_large}/{len_large})"
        );
    }
}
