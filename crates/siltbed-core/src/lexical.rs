//! CJK classification, three-column tokenization (`bi`, `uni`, `ident`), and
//! injection-safe FTS5 query construction per §3.6.

use std::collections::HashSet;
use std::ops::Range;

use crate::recall::MAX_RECALL_QUERY_CHARS;

/// Monotonic tokenizer version stored in `index_meta.tokenizer_version`.
/// Bump whenever tokenization rules change so `index.db` triggers full rebuild.
pub const INDEX_TOKENIZER_VERSION: u32 = 5;

/// Longer tokens are left out, because no query can ask for them. This also limits how far around a
/// part of a text one has to look to know its tokens.
const MAX_TOKEN_CHARS: usize = MAX_RECALL_QUERY_CHARS;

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

/// Tokenchars preserved by `docs_fts`'s `unicode61` tokenizer configuration.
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

/// The tokens of the whole `text` that lie within the bytes `part` of it. If `part` ends in the
/// middle of a word, that does not make another word of what is in front of the cut.
pub fn tokenize_part(text: &str, part: Range<usize>) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut terms_of_run = HashSet::new();
    for (script, run) in runs(text, widen(text, &part, 2 * MAX_TOKEN_CHARS)) {
        terms_of_run.clear();
        for_each_token(text, script, run, |column, bytes| {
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
            .take_while(|ch| is_ident_char(*ch))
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
            let Some(script) = script_of(first) else {
                continue;
            };
            let mut end = start + first.len_utf8();
            while let Some((at, ch)) = chars.next_if(|(_, ch)| script_of(*ch) == Some(script)) {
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
    mut add: impl FnMut(FtsColumn, Range<usize>),
) {
    match script {
        Script::Ident => for_each_word(text, run, &mut |word| add(FtsColumn::Ident, word)),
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
fn term_of(word: &str) -> Option<String> {
    let is_too_long = word.len() > MAX_TOKEN_CHARS && word.chars().nth(MAX_TOKEN_CHARS).is_some();
    let is_wanted = !is_too_long && word.chars().any(char::is_alphanumeric);
    is_wanted.then(|| word.to_lowercase())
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
    for (script, run) in runs(query, 0..query.len()) {
        let has_pairs = query
            .get(run.clone())
            .is_some_and(|run| run.chars().nth(1).is_some());
        for_each_token(query, script, run, |column, bytes| {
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

/// Call `add` with each word in `run`: all of it, its version numbers, and what separators and
/// capital letters divide the rest into.
fn for_each_word(text: &str, run: Range<usize>, add: &mut impl FnMut(Range<usize>)) {
    let word = text.get(run.clone()).unwrap_or("");
    let word = word.trim_end_matches(['.', ':']);
    let end = run.start + word.len();
    add(run.start..end);

    let (mut rest, mut at) = (0, 0);
    while let Some(ch) = word.get(at..).and_then(|rest| rest.chars().next()) {
        let Some((is_version, next)) = scan_version_candidate(word, at) else {
            at += ch.len_utf8();
            continue;
        };
        if is_version {
            for_each_part(text, run.start + rest..run.start + at, add);
            add(run.start + at..run.start + next);
            if matches!(ch, 'v' | 'V') {
                add(run.start + at + 1..run.start + next);
            }
            rest = next;
        }
        at = next;
    }
    for_each_part(text, run.start + rest..end, add);
}

fn scan_version_candidate(s: &str, start: usize) -> Option<(bool, usize)> {
    let bytes = s.as_bytes();
    let &first = bytes.get(start)?;
    let num_start = if first.is_ascii_digit() {
        start
    } else if matches!(first, b'v' | b'V') && bytes.get(start + 1).is_some_and(u8::is_ascii_digit) {
        start + 1
    } else {
        return None;
    };
    if s.get(..start)
        .and_then(|p| p.chars().next_back())
        .is_some_and(char::is_alphanumeric)
    {
        return None;
    }

    let mut p = num_start;
    while bytes.get(p).is_some_and(u8::is_ascii_digit) {
        p += 1;
    }
    let mut dot_count: usize = 0;
    while bytes.get(p) == Some(&b'.') && bytes.get(p + 1).is_some_and(u8::is_ascii_digit) {
        dot_count += 1;
        p += 1;
        while bytes.get(p).is_some_and(u8::is_ascii_digit) {
            p += 1;
        }
    }
    let right_alnum = s
        .get(p..)
        .and_then(|t| t.chars().next())
        .is_some_and(char::is_alphanumeric);
    Some((
        dot_count > 0 && !right_alnum && p - start <= MAX_TOKEN_CHARS,
        p,
    ))
}

fn for_each_part(text: &str, range: Range<usize>, add: &mut impl FnMut(Range<usize>)) {
    let separators = ['/', '@', ':', '#', '$', '_', '-', '.', '+'];
    let part = text.get(range.clone()).unwrap_or("");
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
        for _ in 0..=rng(12) {
            let piece = pieces[rng(pieces.len())];
            let other = pieces[rng(pieces.len())];
            match rng(4) {
                0 => text.push_str(&format!("{piece}{other}").repeat(rng(700))),
                1 => text.push_str(&piece.repeat(rng(1_500))),
                _ => (0..rng(60)).for_each(|_| text.push_str(pieces[rng(pieces.len())])),
            }
        }
        text
    }

    /// Everything in the whole of `text` that may be a token.
    fn all_tokens(text: &str) -> Vec<(Range<usize>, Token)> {
        let mut tokens = Vec::new();
        for (script, run) in runs(text, 0..text.len()) {
            for_each_token(text, script, run.clone(), |column, bytes| {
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
}
