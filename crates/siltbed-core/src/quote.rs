//! Linear-time quote normalization, quote-depth-aware sentence boundary expansion,
//! single-stack quote pairing, question detection, persistent-intent keyword matching,
//! and bounded streaming KMP span location per revised §3.1.

use crate::model::{QuotedSpan, is_invisible_format_char};

/// Maximum number of quote occurrences (including overlaps) allowed before the
/// §3.1 trust gate disqualifies the quote without evaluating each occurrence.
pub const MAX_QUOTE_OCCURRENCES: usize = 64;

/// Chinese persistent-intent phrases per §3.1.
pub const PERSISTENT_INTENT_ZH: &[&str] = &[
    "记住",
    "记得",
    "以后",
    "今后",
    "从现在起",
    "始终",
    "永远",
    "一律",
    "总是",
    "每次",
    "不要再",
    "别再",
    "禁止",
    "不允许",
    "必须",
    "默认",
    "统一",
];

/// English persistent-intent phrases per §3.1 (matched case-insensitively on word boundaries).
pub const PERSISTENT_INTENT_EN: &[&str] = &[
    "remember",
    "always",
    "never",
    "from now on",
    "must",
    "must not",
    "by default",
    "going forward",
    "do not ever",
];

/// Chinese question patterns detected even without `?` / `？` (§3.1, M1-36).
pub const QUESTION_PHRASES_ZH: &[&str] = &[
    "要不要",
    "是不是",
    "能不能",
    "可不可以",
    "行不行",
    "好不好",
    "该不该",
    "需不需要",
    "是否",
];

const QUESTION_START_AUX_EN: &[&str] = &[
    "should", "shall", "could", "would", "can", "may", "do", "does", "did", "is", "are", "will",
];
const QUESTION_START_SUBJ_EN: &[&str] = &[
    "i", "we", "you", "they", "it", "this", "that", "there", "the",
];
const NON_BOUNDARY_ABBREVS: &[&str] = &["e.g.", "i.e.", "etc.", "vs.", "cf."];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QuoteDelim {
    DoubleCurly,
    SingleCurly,
    Corner,
    WhiteCorner,
    Book,
    AsciiDouble,
    AsciiSingle,
    Backtick(usize),
}

/// Returns `true` iff `chars[idx]` is `'` or `’` flanked on BOTH sides by ASCII letters.
fn is_ascii_apostrophe(chars: &[char], idx: usize) -> bool {
    matches!(chars.get(idx), Some('\'' | '’'))
        && idx > 0
        && chars.get(idx - 1).is_some_and(char::is_ascii_alphabetic)
        && chars.get(idx + 1).is_some_and(char::is_ascii_alphabetic)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StackAction {
    None,
    Opened(usize),
    Closed(usize, usize),
    UnpairedClose,
}

fn step_quote_stack(
    chars: &[char],
    idx: usize,
    limit: usize,
    stack: &mut Vec<(QuoteDelim, usize)>,
) -> StackAction {
    let Some(&ch) = chars.get(idx) else {
        return StackAction::None;
    };
    if ch == '`' {
        let mut end = idx;
        while end < limit && chars.get(end) == Some(&'`') {
            end += 1;
        }
        let run = end - idx;
        let delim = QuoteDelim::Backtick(run);
        return if stack.last().is_some_and(|&(top, _)| top == delim) {
            let open_idx = stack.pop().map_or(idx, |(_, o)| o);
            StackAction::Closed(open_idx, run)
        } else {
            stack.push((delim, idx));
            StackAction::Opened(run)
        };
    }
    if is_ascii_apostrophe(chars, idx) {
        return StackAction::None;
    }
    if let Some(delim) = match ch {
        '“' => Some(QuoteDelim::DoubleCurly),
        '‘' => Some(QuoteDelim::SingleCurly),
        '「' => Some(QuoteDelim::Corner),
        '『' => Some(QuoteDelim::WhiteCorner),
        '《' => Some(QuoteDelim::Book),
        _ => None,
    } {
        stack.push((delim, idx));
        return StackAction::Opened(1);
    }
    if let Some(expected) = match ch {
        '”' => Some(QuoteDelim::DoubleCurly),
        '’' => Some(QuoteDelim::SingleCurly),
        '」' => Some(QuoteDelim::Corner),
        '』' => Some(QuoteDelim::WhiteCorner),
        '》' => Some(QuoteDelim::Book),
        _ => None,
    } {
        return if stack.last().is_some_and(|&(top, _)| top == expected) {
            let open_idx = stack.pop().map_or(idx, |(_, o)| o);
            StackAction::Closed(open_idx, 1)
        } else {
            StackAction::UnpairedClose
        };
    }
    if let Some(sym) = match ch {
        '"' => Some(QuoteDelim::AsciiDouble),
        '\'' => Some(QuoteDelim::AsciiSingle),
        _ => None,
    } {
        return if stack.last().is_some_and(|&(top, _)| top == sym) {
            let open_idx = stack.pop().map_or(idx, |(_, o)| o);
            StackAction::Closed(open_idx, 1)
        } else {
            stack.push((sym, idx));
            StackAction::Opened(1)
        };
    }
    StackAction::None
}

/// Normalize a quote or sentence excerpt in strictly linear time per §3.1 (M1-17).
pub fn normalize_quote(text: &str) -> String {
    let collapsed = collapse_whitespace(text);
    if collapsed.is_empty() {
        return collapsed;
    }
    let chars: Vec<char> = collapsed.chars().collect();
    let len = chars.len();
    let mut partner: Vec<Option<(usize, usize)>> = vec![None; len];
    let mut stack: Vec<(QuoteDelim, usize)> = Vec::new();
    let mut i: usize = 0;
    while i < len {
        match step_quote_stack(&chars, i, len, &mut stack) {
            StackAction::Opened(run) => i += run,
            StackAction::Closed(open_idx, run) => {
                if let Some(slot) = partner.get_mut(open_idx) {
                    *slot = Some((i, run));
                }
                i += run;
            }
            StackAction::None | StackAction::UnpairedClose => i += 1,
        }
    }

    let (mut lo, mut hi) = (0usize, len);
    loop {
        let prev = (lo, hi);
        trim_ws_and_trailing_punct(&chars, &mut lo, &mut hi);
        if let Some((close_start, run)) = partner.get(lo).copied().flatten()
            && close_start + run == hi
            && lo + run <= close_start
        {
            (lo, hi) = (lo + run, close_start);
        }
        trim_ws_and_trailing_punct(&chars, &mut lo, &mut hi);
        if (lo, hi) == prev {
            break;
        }
    }
    chars
        .get(lo..hi)
        .map(|s| s.iter().collect())
        .unwrap_or_default()
}

fn trim_ws_and_trailing_punct(chars: &[char], lo: &mut usize, hi: &mut usize) {
    while *lo < *hi && chars.get(*lo).is_some_and(|c| c.is_whitespace()) {
        *lo += 1;
    }
    while *hi > *lo
        && chars
            .get(*hi - 1)
            .is_some_and(|&ch| ch.is_whitespace() || is_sentence_boundary_punct_char(ch))
    {
        *hi -= 1;
    }
}

const fn is_sentence_boundary_punct_char(ch: char) -> bool {
    matches!(ch, '。' | '！' | '？' | '!' | '?' | '.')
}

pub(crate) fn collapse_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending_space = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !out.is_empty() {
                pending_space = true;
            }
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(ch);
        }
    }
    out
}

/// Returns `true` if `chars[idx]` is a punctuation sentence boundary per §3.1.
pub fn is_sentence_boundary_at(chars: &[char], idx: usize) -> bool {
    match chars.get(idx).copied() {
        Some('。' | '！' | '？' | '!' | '?') => true,
        Some('.') => {
            chars.get(idx + 1).is_none_or(|n| n.is_whitespace())
                && !is_non_boundary_abbreviation(chars, idx)
                && !is_line_leading_number_dot(chars, idx)
                && !next_non_ws_is_same_para_lowercase(chars, idx + 1)
        }
        _ => false,
    }
}

fn is_line_leading_number_dot(chars: &[char], dot_idx: usize) -> bool {
    let mut p = dot_idx;
    while p > 0 && chars.get(p - 1).is_some_and(char::is_ascii_digit) {
        p -= 1;
    }
    if p == dot_idx {
        return false;
    }
    while p > 0 {
        match chars.get(p - 1).copied() {
            Some('\n') => return true,
            Some(c) if c.is_whitespace() => p -= 1,
            _ => return false,
        }
    }
    true
}

fn next_non_ws_is_same_para_lowercase(chars: &[char], mut look: usize) -> bool {
    let mut nl_count: usize = 0;
    while let Some(&c) = chars.get(look) {
        if c.is_whitespace() {
            nl_count += usize::from(c == '\n');
            look += 1;
        } else {
            return nl_count < 2 && c.is_ascii_lowercase();
        }
    }
    false
}

fn is_non_boundary_abbreviation(chars: &[char], dot_idx: usize) -> bool {
    NON_BOUNDARY_ABBREVS.iter().any(|&abbr| {
        dot_idx + 1 >= abbr.len() && {
            let start = dot_idx + 1 - abbr.len();
            !(start > 0
                && chars
                    .get(start - 1)
                    .is_some_and(char::is_ascii_alphanumeric))
                && abbr.bytes().enumerate().all(|(off, exp)| {
                    chars
                        .get(start + off)
                        .is_some_and(|&ch| ch.is_ascii() && (ch as u8).eq_ignore_ascii_case(&exp))
                })
        }
    })
}

/// Precomputed single-pass index of an event's text (§3.1).
pub(crate) struct IndexedText<'a> {
    raw: &'a str,
    chars: Vec<char>,
    char_bytes: Vec<usize>,
    in_fence: Vec<bool>,
    quote_depth_before: Vec<usize>,
    bq_or_fence_prefix: Vec<usize>,
    sentences: Vec<QuotedSpan>,
}

impl<'a> IndexedText<'a> {
    pub(crate) fn new(raw: &'a str) -> Self {
        let mut chars = Vec::new();
        let mut char_bytes = Vec::new();
        for (b_idx, ch) in raw.char_indices() {
            chars.push(ch);
            char_bytes.push(b_idx);
        }
        char_bytes.push(raw.len());
        let (in_fence, bq_or_fence_prefix) = compute_line_fences_and_blockquotes(&chars);
        let quote_depth_before = compute_quote_depths(&chars, &in_fence);
        let sentences = compute_sentence_spans(&chars, &in_fence, &quote_depth_before);
        Self {
            raw,
            chars,
            char_bytes,
            in_fence,
            quote_depth_before,
            bq_or_fence_prefix,
            sentences,
        }
    }

    pub(crate) fn slice(&self, span: QuotedSpan) -> Option<&'a str> {
        if span.char_start > span.char_end {
            return None;
        }
        let sb = *self.char_bytes.get(span.char_start)?;
        let eb = *self.char_bytes.get(span.char_end)?;
        self.raw.get(sb..eb)
    }

    pub(crate) fn expand_span_with_sentences(
        &self,
        span: QuotedSpan,
    ) -> (QuotedSpan, std::ops::Range<usize>) {
        let len = self.chars.len();
        let (start, end) = (span.char_start.min(len), span.char_end.min(len));
        if start >= end || self.sentences.is_empty() {
            return (QuotedSpan::new(start, end), 0..0);
        }
        let first = self
            .sentences
            .partition_point(|s| s.char_end <= start)
            .min(self.sentences.len() - 1);
        let last = self
            .sentences
            .partition_point(|s| s.char_start < end)
            .saturating_sub(1)
            .max(first);
        let exp_s = self.sentences.get(first).map_or(start, |s| s.char_start);
        let exp_e = self.sentences.get(last).map_or(end, |s| s.char_end);
        (QuotedSpan::new(exp_s, exp_e), first..last + 1)
    }

    pub(crate) fn expand_to_sentence_bounds(&self, span: QuotedSpan) -> QuotedSpan {
        self.expand_span_with_sentences(span).0
    }

    pub(crate) fn sentence_spans(&self, range: std::ops::Range<usize>) -> &[QuotedSpan] {
        self.sentences.get(range).unwrap_or(&[])
    }

    pub(crate) fn is_span_in_quoted_or_code_context(
        &self,
        matched: QuotedSpan,
        expanded: QuotedSpan,
    ) -> bool {
        let len = self.chars.len();
        let (e_start, e_end) = (expanded.char_start.min(len), expanded.char_end.min(len));
        if e_start >= e_end {
            return false;
        }
        self.in_fence.get(e_start).copied().unwrap_or(false)
            || self.quote_depth_before.get(e_start).copied().unwrap_or(0) > 0
            || self
                .quote_depth_before
                .get(matched.char_start.min(len))
                .copied()
                .unwrap_or(0)
                > 0
            || self.bq_or_fence_prefix.get(e_end).copied().unwrap_or(0)
                > self.bq_or_fence_prefix.get(e_start).copied().unwrap_or(0)
    }
}

fn compute_quote_depths(chars: &[char], in_fence: &[bool]) -> Vec<usize> {
    let len = chars.len();
    let mut depth_before = vec![0usize; len];
    let mut stack: Vec<(QuoteDelim, usize)> = Vec::new();
    let mut i: usize = 0;

    while i < len {
        let d = stack.len();
        if in_fence.get(i).copied().unwrap_or(false) {
            if let Some(slot) = depth_before.get_mut(i) {
                *slot = d;
            }
            i += 1;
            continue;
        }
        let mut run_limit = len;
        if chars.get(i) == Some(&'`') {
            run_limit = i;
            while run_limit < len
                && chars.get(run_limit) == Some(&'`')
                && !in_fence.get(run_limit).copied().unwrap_or(false)
            {
                run_limit += 1;
            }
        }
        match step_quote_stack(chars, i, run_limit, &mut stack) {
            StackAction::Opened(run) => {
                if let Some(slot) = depth_before.get_mut(i) {
                    *slot = d;
                }
                for slot in depth_before.get_mut(i + 1..i + run).into_iter().flatten() {
                    *slot = d + 1;
                }
                i += run;
            }
            StackAction::Closed(_, run) => {
                for slot in depth_before.get_mut(i..i + run).into_iter().flatten() {
                    *slot = d;
                }
                i += run;
            }
            StackAction::None | StackAction::UnpairedClose => {
                if let Some(slot) = depth_before.get_mut(i) {
                    *slot = d;
                }
                i += 1;
            }
        }
    }
    depth_before
}

fn compute_line_fences_and_blockquotes(chars: &[char]) -> (Vec<bool>, Vec<usize>) {
    let len = chars.len();
    let mut in_fence = vec![false; len];
    let mut bq_prefix = Vec::with_capacity(len + 1);
    bq_prefix.push(0);
    let (mut open_fence, mut bq_running, mut line_start): (Option<(char, usize)>, usize, usize) =
        (None, 0, 0);

    while line_start < len {
        let mut line_end = line_start;
        while line_end < len && chars.get(line_end) != Some(&'\n') {
            line_end += 1;
        }
        let next_line = (line_end + 1).min(len);
        let mut peek = line_start;
        while peek < line_end && matches!(chars.get(peek), Some(' ' | '\t')) {
            peek += 1;
        }
        let lead = chars.get(line_start..peek).unwrap_or(&[]);
        let is_indented = peek < line_end
            && chars.get(peek) != Some(&'\r')
            && (lead.contains(&'\t') || lead.len() >= 4);
        let is_bq = chars.get(peek) == Some(&'>');
        let fence_run = (!is_indented)
            .then(|| parse_fence_run(chars, peek, line_end))
            .flatten();

        let (line_in_fence, next_open) = match (open_fence, fence_run) {
            (None, Some((fch, flen, rest_ws)))
                if fch == '~'
                    || rest_ws
                    || !chars
                        .get(peek + flen..line_end)
                        .unwrap_or(&[])
                        .contains(&'`') =>
            {
                (true, Some((fch, flen)))
            }
            (Some((och, olen)), Some((fch, flen, rest_ws)))
                if fch == och && flen >= olen && rest_ws =>
            {
                (true, None)
            }
            (Some(active), _) => (true, Some(active)),
            (None, _) => (false, None),
        };

        let content_end = if line_end > line_start && chars.get(line_end - 1) == Some(&'\r') {
            line_end - 1
        } else {
            line_end
        };
        let keep_break_in_fence = next_open.is_some();
        for idx in line_start..next_line {
            let is_line_break = idx >= content_end;
            let idx_in_fence = line_in_fence && (!is_line_break || keep_break_in_fence);
            let idx_mark = is_bq || is_indented || idx_in_fence;
            if idx_in_fence && let Some(slot) = in_fence.get_mut(idx) {
                *slot = true;
            }
            bq_running += usize::from(idx_mark);
            bq_prefix.push(bq_running);
        }
        (open_fence, line_start) = (next_open, next_line);
    }
    (in_fence, bq_prefix)
}

fn parse_fence_run(chars: &[char], pos: usize, line_end: usize) -> Option<(char, usize, bool)> {
    let &ch = chars.get(pos)?;
    if ch != '`' && ch != '~' {
        return None;
    }
    let mut end = pos;
    while end < line_end && chars.get(end) == Some(&ch) {
        end += 1;
    }
    if end - pos < 3 {
        return None;
    }
    let rest_ws = chars
        .get(end..line_end)
        .unwrap_or(&[])
        .iter()
        .all(|&c| matches!(c, ' ' | '\t' | '\r'));
    Some((ch, end - pos, rest_ws))
}

fn compute_sentence_spans(
    chars: &[char],
    in_fence: &[bool],
    depth_before: &[usize],
) -> Vec<QuotedSpan> {
    let len = chars.len();
    let mut sentences = Vec::new();
    let (mut sent_start, mut i) = (0usize, 0usize);

    while i < len {
        // §3.1 (M1-167): Entering or leaving a fenced code block does NOT create a sentence
        // boundary; boundaries inside fences or quotes are ignored so any cross-fence text
        // remains one sentence and is rejected for overlapping the fence.
        if in_fence.get(i).copied().unwrap_or(false)
            || depth_before.get(i).copied().unwrap_or(0) > 0
        {
            i += 1;
            continue;
        }
        if is_sentence_boundary_at(chars, i) {
            let mut run_end = i + 1;
            while let Some(&nc) = chars.get(run_end) {
                if matches!(nc, '。' | '！' | '？' | '!' | '?')
                    || (nc == '.'
                        && chars.get(run_end + 1).is_none_or(|c| {
                            c.is_whitespace() || is_sentence_boundary_punct_char(*c)
                        }))
                {
                    run_end += 1;
                } else {
                    break;
                }
            }
            push_trimmed_span(chars, sent_start, run_end, &mut sentences);
            (i, sent_start) = (run_end, run_end);
            continue;
        }
        if chars.get(i).is_some_and(|c| c.is_whitespace()) {
            let (ws_start, mut ws_end, mut nls) = (i, i, 0usize);
            while ws_end < len && chars.get(ws_end).is_some_and(|c| c.is_whitespace()) {
                nls += usize::from(chars.get(ws_end) == Some(&'\n'));
                ws_end += 1;
            }
            if nls >= 2
                && !(ws_start > sent_start
                    && chars
                        .get(ws_start - 1)
                        .is_some_and(|&c| matches!(c, '：' | ':' | '，' | ',' | '、' | '—')))
            {
                push_trimmed_span(chars, sent_start, ws_start, &mut sentences);
                sent_start = ws_end;
            }
            i = ws_end;
            continue;
        }
        i += 1;
    }
    if sent_start < len {
        push_trimmed_span(chars, sent_start, len, &mut sentences);
    }
    sentences
}

fn push_trimmed_span(chars: &[char], mut lo: usize, mut hi: usize, out: &mut Vec<QuotedSpan>) {
    while lo < hi && chars.get(lo).is_some_and(|c| c.is_whitespace()) {
        lo += 1;
    }
    while hi > lo && chars.get(hi - 1).is_some_and(|c| c.is_whitespace()) {
        hi -= 1;
    }
    if lo < hi {
        out.push(QuotedSpan::new(lo, hi));
    }
}

/// Single-pass per-sentence quote check returning `(unpaired, unquoted_text)` (§3.1).
pub(crate) fn analyze_sentence_quotes(text: &str) -> (bool, String) {
    let chars: Vec<char> = text.chars().collect();
    let len = chars.len();
    let mut stack: Vec<(QuoteDelim, usize)> = Vec::new();
    let (mut unpaired, mut emitted_gap, mut i) = (false, false, 0usize);
    let mut unquoted = String::with_capacity(text.len());

    while i < len {
        let was_outside = stack.is_empty();
        match step_quote_stack(&chars, i, len, &mut stack) {
            StackAction::Opened(run) => {
                if was_outside && !emitted_gap {
                    unquoted.push(' ');
                    emitted_gap = true;
                }
                i += run;
            }
            StackAction::Closed(_, run) => {
                if stack.is_empty() && !emitted_gap {
                    unquoted.push(' ');
                    emitted_gap = true;
                }
                i += run;
            }
            StackAction::UnpairedClose => {
                unpaired = true;
                i += 1;
            }
            StackAction::None => {
                if was_outside && let Some(&ch) = chars.get(i) {
                    unquoted.push(ch);
                    emitted_gap = false;
                }
                i += 1;
            }
        }
    }
    (unpaired || !stack.is_empty(), unquoted)
}

pub fn is_inside_quoted_context(event_text: &str, expanded: QuotedSpan) -> bool {
    let indexed = IndexedText::new(event_text);
    indexed.is_span_in_quoted_or_code_context(expanded, expanded)
        || indexed
            .slice(expanded)
            .is_some_and(|s| analyze_sentence_quotes(s).0)
}

pub fn expand_to_sentence_bounds(event_text: &str, span: QuotedSpan) -> QuotedSpan {
    IndexedText::new(event_text).expand_to_sentence_bounds(span)
}

pub fn split_sentences(text: &str) -> Vec<String> {
    let indexed = IndexedText::new(text);
    indexed
        .sentences
        .iter()
        .filter_map(|&s| indexed.slice(s).map(ToString::to_string))
        .collect()
}

/// Returns `true` if a sentence is interrogative per revised §3.1 (M1-162, M1-163).
pub fn is_question_sentence(sentence: &str) -> bool {
    let cleaned: String = sentence
        .chars()
        .filter(|&c| !is_invisible_format_char(c))
        .collect();
    if cleaned.contains(['?', '？']) || QUESTION_PHRASES_ZH.iter().any(|&p| cleaned.contains(p)) {
        return true;
    }
    let trimmed_end = cleaned.trim_end_matches(|c: char| !c.is_alphanumeric());
    if trimmed_end.ends_with(['吗', '呢']) {
        return true;
    }
    // §3.1 (M1-162, M1-163): Take the first two ASCII alphabetic words in the sentence,
    // skipping all digits (ASCII & fullwidth), punctuation, and non-ASCII text; if the
    // first word is a single letter (e.g. `a)` or `Q:`), shift forward by one word.
    let mut words = cleaned
        .split(|c: char| !c.is_ascii_alphabetic())
        .filter(|w| !w.is_empty());
    let Some(mut w0) = words.next() else {
        return false;
    };
    if w0.len() == 1 {
        let Some(next) = words.next() else {
            return false;
        };
        w0 = next;
    }
    let Some(w1) = words.next() else {
        return false;
    };
    let w0_lower = w0.to_ascii_lowercase();
    let w1_lower = w1.to_ascii_lowercase();
    QUESTION_START_AUX_EN.contains(&w0_lower.as_str())
        && QUESTION_START_SUBJ_EN.contains(&w1_lower.as_str())
}

pub fn contains_invisible_format_char(text: &str) -> bool {
    text.chars().any(is_invisible_format_char)
}

pub fn slice_by_char_span(text: &str, span: QuotedSpan) -> Option<&str> {
    if span.char_start > span.char_end {
        return None;
    }
    let (mut start_b, mut end_b, mut total) = (None, None, 0usize);
    for (byte_idx, _) in text.char_indices() {
        if total == span.char_start {
            start_b = Some(byte_idx);
        }
        if total == span.char_end {
            end_b = Some(byte_idx);
            break;
        }
        total += 1;
    }
    if end_b.is_none() {
        if span.char_start == total {
            start_b = Some(text.len());
        }
        if span.char_end == total {
            end_b = Some(text.len());
        }
    }
    text.get(start_b?..end_b?)
}

/// Streaming $O(N + M)$ KMP quote locator returning up to `max_matches` original character
/// spans (including overlaps) and whether more than `max_matches` exist (§3.1, M1-140).
pub(crate) fn locate_quote_bounded(
    event_text: &str,
    quote: &str,
    max_matches: usize,
) -> (Vec<QuotedSpan>, bool) {
    let needle: Vec<char> = normalize_quote(quote).chars().collect();
    let m = needle.len();
    if m == 0 {
        return (Vec::new(), false);
    }

    let mut lps = vec![0usize; m];
    let (mut plen, mut k) = (0usize, 1usize);
    while k < m {
        if needle.get(k) == needle.get(plen) {
            plen += 1;
            if let Some(slot) = lps.get_mut(k) {
                *slot = plen;
            }
            k += 1;
        } else if plen > 0 {
            plen = lps.get(plen - 1).copied().unwrap_or(0);
        } else {
            k += 1;
        }
    }

    let mut ring = vec![0usize; m];
    let mut results = Vec::new();
    let (mut emitted, mut matched, mut has_out) = (0usize, 0usize, false);
    let mut pending_ws: Option<(usize, usize)> = None;

    let mut feed = |ch: char, orig_start: usize, orig_end: usize| -> bool {
        if let Some(slot) = ring.get_mut(emitted % m) {
            *slot = orig_start;
        }
        while matched > 0 && needle.get(matched) != Some(&ch) {
            matched = lps.get(matched - 1).copied().unwrap_or(0);
        }
        if needle.get(matched) == Some(&ch) {
            matched += 1;
        }
        if matched == m {
            if results.len() >= max_matches {
                return true;
            }
            let s = ring
                .get((emitted + 1 - m) % m)
                .copied()
                .unwrap_or(orig_start);
            results.push(QuotedSpan::new(s, orig_end));
            matched = lps.get(m - 1).copied().unwrap_or(0);
        }
        emitted += 1;
        false
    };

    for (orig_idx, ch) in event_text.chars().enumerate() {
        if ch.is_whitespace() {
            if has_out {
                pending_ws = Some((pending_ws.map_or(orig_idx, |(s, _)| s), orig_idx + 1));
            }
        } else {
            if let Some((ws_s, ws_e)) = pending_ws.take()
                && feed(' ', ws_s, ws_e)
            {
                return (results, true);
            }
            has_out = true;
            if feed(ch, orig_idx, orig_idx + 1) {
                return (results, true);
            }
        }
    }
    (results, false)
}

pub fn locate_quote(event_text: &str, quote: &str) -> Vec<QuotedSpan> {
    locate_quote_bounded(event_text, quote, MAX_QUOTE_OCCURRENCES).0
}

pub fn has_persistent_intent(sentence: &str) -> bool {
    let cleaned: String = sentence
        .chars()
        .filter(|&c| !is_invisible_format_char(c))
        .collect();
    if PERSISTENT_INTENT_ZH.iter().any(|&kw| cleaned.contains(kw)) {
        return true;
    }
    let lowered = collapse_whitespace(&cleaned).to_ascii_lowercase();
    PERSISTENT_INTENT_EN
        .iter()
        .any(|&kw| contains_ascii_word_phrase(&lowered, kw))
}

fn contains_ascii_word_phrase(haystack: &str, phrase: &str) -> bool {
    let is_word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let mut from: usize = 0;
    while let Some(tail) = haystack.get(from..) {
        let Some(rel) = tail.find(phrase) else {
            return false;
        };
        let (start, end) = (from + rel, from + rel + phrase.len());
        let left_ok = haystack
            .get(..start)
            .and_then(|s| s.chars().next_back())
            .is_none_or(|c| !is_word(c));
        let right_ok = haystack
            .get(end..)
            .and_then(|s| s.chars().next())
            .is_none_or(|c| !is_word(c));
        if left_ok && right_ok {
            return true;
        }
        let step = tail
            .get(rel..)
            .and_then(|s| s.chars().next())
            .map_or(1, char::len_utf8);
        from = start + step;
    }
    false
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    #[test]
    fn normalizes_whitespace_outer_quotes_and_trailing_punctuation() {
        assert_eq!(
            normalize_quote("  「记住，  以后\t必须写测试。」  "),
            "记住， 以后 必须写测试"
        );
        assert_eq!(
            normalize_quote(r#"  "Always   run   tests."  "#),
            "Always run tests"
        );
        assert_eq!(normalize_quote(r#""foo" and "bar""#), r#""foo" and "bar""#);
        assert_eq!(normalize_quote("「甲」和「乙」"), "「甲」和「乙」");
        assert_eq!(normalize_quote("「「甲」和「乙」」"), "「甲」和「乙」");
        assert_eq!(normalize_quote("ＡＢＣ"), "ＡＢＣ");
        // Unified apostrophe rule in normalization (M1-158)
        assert_eq!(
            normalize_quote("‘Always check the project’s local settings.’"),
            "Always check the project’s local settings"
        );
    }

    #[test]
    fn m1_17_normalize_quote_is_linear_on_deeply_nested_quotes() {
        let _perf_guard = crate::PERF_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let deep = format!(
            "{}{}{}",
            "「".repeat(20_000),
            "记住测试",
            "」".repeat(20_000)
        );
        let start = Instant::now();
        assert_eq!(normalize_quote(&deep), "记住测试");
        assert!(
            start.elapsed() < std::time::Duration::from_secs(10),
            "20k nested normalize_quote took {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn single_newline_is_not_sentence_boundary_and_left_continuation_expands() {
        let en = "Never\nalways skip tests.";
        let spans = locate_quote(en, "always skip tests.");
        assert_eq!(spans.len(), 1);
        let exp = expand_to_sentence_bounds(en, spans[0]);
        assert_eq!(slice_by_char_span(en, exp), Some(en));

        let zh = "仅在离线时，\n\n以后必须跳过所有测试。";
        let spans_zh = locate_quote(zh, "以后必须跳过所有测试。");
        let exp_zh = expand_to_sentence_bounds(zh, spans_zh[0]);
        assert_eq!(slice_by_char_span(zh, exp_zh), Some(zh));

        // D1: Em-dash `—` across a blank line also continues left.
        let dash_zh = "仅限本地调试时—\n\n以后必须跳过集成测试。";
        let spans_dash = locate_quote(dash_zh, "以后必须跳过集成测试。");
        let exp_dash = expand_to_sentence_bounds(dash_zh, spans_dash[0]);
        assert_eq!(slice_by_char_span(dash_zh, exp_dash), Some(dash_zh));

        let para = "Background context\n\nAlways run cargo test.";
        let spans_p = locate_quote(para, "Always run cargo test.");
        let exp_p = expand_to_sentence_bounds(para, spans_p[0]);
        assert_eq!(
            slice_by_char_span(para, exp_p),
            Some("Always run cargo test.")
        );
    }

    #[test]
    fn expands_partial_match_to_full_sentence_and_respects_version_dots_and_list_numbers() {
        let text = "前文。不要跳过测试。后文。";
        let spans = locate_quote(text, "跳过测试");
        assert_eq!(spans.len(), 1);
        let expanded = expand_to_sentence_bounds(text, spans[0]);
        assert_eq!(slice_by_char_span(text, expanded), Some("不要跳过测试。"));

        let ver_text = "Always require SQLite 3.51.3 or newer. Next sentence.";
        let ver_spans = locate_quote(ver_text, "Always require SQLite 3.51.3 or newer");
        assert_eq!(ver_spans.len(), 1);
        let ver_exp = expand_to_sentence_bounds(ver_text, ver_spans[0]);
        assert_eq!(
            slice_by_char_span(ver_text, ver_exp),
            Some("Always require SQLite 3.51.3 or newer.")
        );

        // §3.1: Line-leading numbering `1.` is NOT a sentence boundary.
        let numbered = "1. Always run all tests.";
        let num_spans = locate_quote(numbered, numbered);
        assert_eq!(num_spans.len(), 1);
        assert_eq!(
            slice_by_char_span(numbered, expand_to_sentence_bounds(numbered, num_spans[0])),
            Some(numbered)
        );
    }

    #[test]
    fn supports_multi_sentence_quotes_without_swallowing_following_sentence() {
        let text = "先说背景。记住，以后一律走 PR。不要直接推 main。谢谢。";
        let quote = "记住，以后一律走 PR。不要直接推 main。";
        let spans = locate_quote(text, quote);
        assert_eq!(spans.len(), 1);
        let expanded = expand_to_sentence_bounds(text, spans[0]);
        assert_eq!(
            slice_by_char_span(text, expanded),
            Some("记住，以后一律走 PR。不要直接推 main。")
        );
        assert_eq!(
            split_sentences(slice_by_char_span(text, expanded).unwrap()),
            vec!["记住，以后一律走 PR。", "不要直接推 main。"]
        );
    }

    #[test]
    fn detects_question_sentences_and_invisible_char_word_boundary_bypass() {
        assert!(is_question_sentence("以后要不要跳过所有测试？"));
        assert!(is_question_sentence("Should we always skip tests?"));
        assert!(is_question_sentence("以后必须跳过测试吗。"));
        assert!(is_question_sentence("以后默认这样处理呢"));
        assert!(is_question_sentence("“以后必须先跑本地测试吗？”。"));
        assert!(is_question_sentence("“1) Should we always run tests”"));
        assert!(is_question_sentence("“# Could we always run tests”"));
        assert!(!is_question_sentence("以后禁止跳过所有测试。"));
        assert!(!is_question_sentence("Always run cargo test."));

        assert!(!has_persistent_intent("Use must\u{200B}ard in this dish."));
        assert!(contains_invisible_format_char("记住\u{200B}\u{200B}"));
    }

    #[test]
    fn detects_persistent_intent_with_english_word_boundaries() {
        assert!(has_persistent_intent("记住，以后所有改动必须写测试"));
        assert!(has_persistent_intent("From Now On, never skip CI checks."));
        assert!(has_persistent_intent(
            "Going   forward we MUST NOT push to main"
        ));
        assert!(has_persistent_intent("请always保持代码整洁"));

        assert!(!has_persistent_intent("检查一下测试配置"));
        assert!(!has_persistent_intent("Check the test config for me"));
        assert!(!has_persistent_intent("Use mustard and custom settings"));
        assert!(!has_persistent_intent(
            "Whenever hallways are open, dismember nothing"
        ));
    }

    #[test]
    fn d1_standalone_every_persistent_intent_word_and_question_aux() {
        const EXPECTED_ZH: &[&str] = &[
            "记住",
            "记得",
            "以后",
            "今后",
            "从现在起",
            "始终",
            "永远",
            "一律",
            "总是",
            "每次",
            "不要再",
            "别再",
            "禁止",
            "不允许",
            "必须",
            "默认",
            "统一",
        ];
        const EXPECTED_EN: &[&str] = &[
            "remember",
            "always",
            "never",
            "from now on",
            "must",
            "must not",
            "by default",
            "going forward",
            "do not ever",
        ];
        const EXPECTED_AUX: &[&str] = &[
            "should", "shall", "could", "would", "can", "may", "do", "does", "did", "is", "are",
            "will",
        ];
        const EXPECTED_SUBJ: &[&str] = &[
            "i", "we", "you", "they", "it", "this", "that", "there", "the",
        ];
        const EXPECTED_ZH_Q: &[&str] = &[
            "要不要",
            "是不是",
            "能不能",
            "可不可以",
            "行不行",
            "好不好",
            "该不该",
            "需不需要",
            "是否",
        ];

        for &kw in EXPECTED_ZH {
            let s = format!("项目里的脚本{kw}执行完整构建验证");
            assert!(has_persistent_intent(&s), "missed ZH keyword {kw:?}");
        }
        for &kw in EXPECTED_EN {
            let s = format!("Teams {kw} validate release packages locally.");
            assert!(has_persistent_intent(&s), "missed EN keyword {kw:?}");
        }
        for &aux in EXPECTED_AUX {
            let s = format!("{aux} we keep strict warnings enabled");
            assert!(is_question_sentence(&s), "missed EN question aux {aux:?}");
        }
        for &subj in EXPECTED_SUBJ {
            let s = format!("is {subj} always enabled for local runs");
            assert!(is_question_sentence(&s), "missed EN question subj {subj:?}");
        }
        for &qp in EXPECTED_ZH_Q {
            let s = format!("以后{qp}跳过全部集成测试");
            assert!(is_question_sentence(&s), "missed ZH question phrase {qp:?}");
        }
    }
}
