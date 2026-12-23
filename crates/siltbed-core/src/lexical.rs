//! CJK classification, three-column tokenization (`bi`, `uni`, `ident`), and
//! injection-safe FTS5 query construction per §3.6.

use std::collections::HashSet;

/// Monotonic tokenizer version stored in `index_meta.tokenizer_version`.
/// Bump whenever tokenization rules change so `index.db` triggers full rebuild.
pub const INDEX_TOKENIZER_VERSION: u32 = 3;

/// Returns `true` if `ch` is a CJK ideograph (including Extensions A–J and
/// Compatibility blocks), Hiragana, Katakana (excluding U+30FB middle dot), or
/// Hangul letter/syllable.
///
/// Only covers lexical script characters (not CJK punctuation) so punctuation
/// cleanly breaks CJK bigram runs.
pub fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x1100..=0x11FF       // Hangul Jamo
        | 0x3040..=0x309F     // Hiragana
        | 0x30A0..=0x30FA     // Katakana (before U+30FB middle dot, M1-106)
        | 0x30FC..=0x30FF     // Katakana (after U+30FB middle dot, M1-106)
        | 0x3130..=0x318F     // Hangul Compatibility Jamo
        | 0x31F0..=0x31FF     // Katakana Phonetic Extensions
        | 0x3400..=0x4DBF     // CJK Unified Ideographs Extension A
        | 0x4E00..=0x9FFF     // CJK Unified Ideographs
        | 0xA960..=0xA97F     // Hangul Jamo Extended-A
        | 0xAC00..=0xD7AF     // Hangul Syllables
        | 0xD7B0..=0xD7FF     // Hangul Jamo Extended-B
        | 0xF900..=0xFAFF     // CJK Compatibility Ideographs
        | 0xFF66..=0xFF9F     // Halfwidth Katakana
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

/// Tokenized representation matching the three `docs_fts` columns.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TokenizedText {
    /// Adjacent CJK bigrams from each contiguous CJK run.
    pub bi: Vec<String>,
    /// Individual CJK characters.
    pub uni: Vec<String>,
    /// Lowercased non-CJK tokens plus camelCase/snake_case/kebab-case/path splits.
    pub ident: Vec<String>,
}

impl TokenizedText {
    pub fn bi_text(&self) -> String {
        self.bi.join(" ")
    }

    pub fn uni_text(&self) -> String {
        self.uni.join(" ")
    }

    pub fn ident_text(&self) -> String {
        self.ident.join(" ")
    }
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

/// Tokenize text for `docs_fts(bi, uni, ident)`.
pub fn tokenize(text: &str) -> TokenizedText {
    let mut out = TokenizedText::default();
    let mut cjk_run: Vec<char> = Vec::new();
    let mut ident_run = String::new();

    for ch in text.chars() {
        if is_cjk(ch) {
            flush_ident_run(&mut ident_run, &mut out.ident);
            cjk_run.push(ch);
        } else if is_ident_char(ch) {
            flush_cjk_run(&mut cjk_run, &mut out.bi, &mut out.uni);
            ident_run.push(ch);
        } else {
            flush_cjk_run(&mut cjk_run, &mut out.bi, &mut out.uni);
            flush_ident_run(&mut ident_run, &mut out.ident);
        }
    }

    flush_cjk_run(&mut cjk_run, &mut out.bi, &mut out.uni);
    flush_ident_run(&mut ident_run, &mut out.ident);
    out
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

    let mut cjk_run: Vec<char> = Vec::new();
    let mut ident_run = String::new();

    let mut push_term = |column: FtsColumn, term: String| {
        if term.is_empty() {
            return;
        }
        let qt = QueryTerm { column, term };
        if seen.insert(qt.clone()) {
            terms.push(qt);
        }
    };

    for ch in query.chars() {
        if is_cjk(ch) {
            flush_ident_query(&mut ident_run, &mut push_term);
            cjk_run.push(ch);
        } else if is_ident_char(ch) {
            flush_cjk_query(&mut cjk_run, &mut push_term);
            ident_run.push(ch);
        } else {
            flush_cjk_query(&mut cjk_run, &mut push_term);
            flush_ident_query(&mut ident_run, &mut push_term);
        }
    }

    flush_cjk_query(&mut cjk_run, &mut push_term);
    flush_ident_query(&mut ident_run, &mut push_term);

    if terms.is_empty() {
        return None;
    }

    let expression = match_any(&terms);
    Some(FtsQuery { expression, terms })
}

/// An FTS5 expression for documents with at least one of `terms`.
pub fn match_any<'t>(terms: impl IntoIterator<Item = &'t QueryTerm>) -> String {
    join_terms(terms, " OR ")
}

/// An FTS5 expression for documents with all of `terms`.
pub fn match_all<'t>(terms: impl IntoIterator<Item = &'t QueryTerm>) -> String {
    join_terms(terms, " AND ")
}

fn join_terms<'t>(terms: impl IntoIterator<Item = &'t QueryTerm>, operator: &str) -> String {
    let terms: Vec<String> = terms
        .into_iter()
        .map(|term| format!("{}:{}", term.column.as_str(), escape_fts_term(&term.term)))
        .collect();
    terms.join(operator)
}

fn flush_cjk_run(run: &mut Vec<char>, bi: &mut Vec<String>, uni: &mut Vec<String>) {
    for &c in run.iter() {
        uni.push(c.to_string());
    }
    for pair in run.windows(2) {
        if let [a, b] = pair {
            bi.push(format!("{a}{b}"));
        }
    }
    run.clear();
}

fn flush_cjk_query(run: &mut Vec<char>, push: &mut impl FnMut(FtsColumn, String)) {
    if run.len() == 1 {
        if let Some(&ch) = run.first() {
            push(FtsColumn::Uni, ch.to_string());
        }
    } else {
        for pair in run.windows(2) {
            if let [a, b] = pair {
                push(FtsColumn::Bi, format!("{a}{b}"));
            }
        }
    }
    run.clear();
}

fn flush_ident_run(run: &mut String, out: &mut Vec<String>) {
    if !run.is_empty() {
        out.extend(expand_ident_token(run));
        run.clear();
    }
}

fn flush_ident_query(run: &mut String, push: &mut impl FnMut(FtsColumn, String)) {
    if !run.is_empty() {
        for tok in expand_ident_token(run) {
            push(FtsColumn::Ident, tok);
        }
        run.clear();
    }
}

fn expand_ident_token(raw: &str) -> Vec<String> {
    let cleaned = raw.trim_end_matches(['.', ':']);
    if !cleaned.chars().any(char::is_alphanumeric) {
        return Vec::new();
    }
    let mut out = vec![cleaned.to_lowercase()];
    let mut seen: HashSet<String> = out.iter().cloned().collect();

    let (mut non_ver_start, mut i) = (0usize, 0usize);
    while i < cleaned.len() {
        if let Some((matched, next_i)) = scan_version_candidate(cleaned, i) {
            if matched {
                if let Some(prefix) = cleaned.get(non_ver_start..i)
                    && !prefix.is_empty()
                {
                    emit_non_version_segment(prefix, &mut seen, &mut out);
                }
                if let Some(ver) = cleaned.get(i..next_i) {
                    emit_version_token(ver, &mut seen, &mut out);
                }
                non_ver_start = next_i;
            }
            i = next_i;
            continue;
        }
        i = cleaned
            .get(i..)
            .and_then(|s| s.chars().next())
            .map_or(cleaned.len(), |c| i + c.len_utf8());
    }
    if let Some(tail) = cleaned.get(non_ver_start..)
        && !tail.is_empty()
    {
        emit_non_version_segment(tail, &mut seen, &mut out);
    }
    out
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
    Some((dot_count > 0 && !right_alnum, p))
}

fn emit_version_token(raw_ver: &str, seen: &mut HashSet<String>, out: &mut Vec<String>) {
    let lower = raw_ver.to_lowercase();
    if seen.insert(lower.clone()) {
        out.push(lower.clone());
    }
    if let Some(rest) = lower.strip_prefix('v')
        && !rest.is_empty()
        && seen.insert(rest.to_string())
    {
        out.push(rest.to_string());
    }
}

fn emit_non_version_segment(segment: &str, seen: &mut HashSet<String>, out: &mut Vec<String>) {
    let mut emit = |s: &str| {
        let lower = s.to_lowercase();
        if lower.chars().any(char::is_alphanumeric) && seen.insert(lower.clone()) {
            out.push(lower);
        }
    };
    for seg in segment.split(['/', '@', ':', '#', '$', '_', '-', '.', '+']) {
        if !seg.is_empty() {
            emit(seg);
            for part in split_camel_case(seg) {
                emit(&part);
            }
        }
    }
}

fn split_camel_case(segment: &str) -> Vec<String> {
    let chars: Vec<char> = segment.chars().collect();
    if chars.len() <= 1 {
        return Vec::new();
    }
    let (mut parts, mut start) = (Vec::new(), 0usize);
    for i in 1..chars.len() {
        let (Some(&prev), Some(&curr)) = (chars.get(i - 1), chars.get(i)) else {
            continue;
        };
        let next = chars.get(i + 1).copied();
        let boundary = ((prev.is_lowercase() || prev.is_ascii_digit()) && curr.is_uppercase())
            || (prev.is_uppercase() && curr.is_uppercase() && next.is_some_and(char::is_lowercase));
        if boundary {
            if let Some(slice) = chars.get(start..i) {
                parts.push(slice.iter().collect());
            }
            start = i;
        }
    }
    if start > 0
        && let Some(slice) = chars.get(start..)
    {
        parts.push(slice.iter().collect());
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_cjk_covers_ideograph_extensions_kana_and_hangul() {
        assert!(is_cjk('记')); // CJK Unified Ideographs
        assert!(is_cjk('\u{3400}')); // Extension A
        assert!(is_cjk('\u{20000}')); // Extension B
        assert!(is_cjk('\u{30000}')); // Extension G
        assert!(is_cjk('\u{F900}')); // Compatibility Ideographs
        assert!(is_cjk('あ')); // Hiragana
        assert!(is_cjk('カ')); // Katakana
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
        assert_eq!(x_rep.ident.len(), 2);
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
        assert_eq!(tx.ident.len(), 2);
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
