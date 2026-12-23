//! Layer 2 proximity fallback redactor (§3.5, M1-160, M1-161, M1-180..M1-182).
//!
//! Single left-to-right pass over the Layer-1-converged text maintaining one remaining
//! ordinary-character budget (`PROXIMITY_BUDGET = 200`):
//! - Each non-excluded keyword occurrence (including overlapping or slice-internal ones)
//!   resets the remaining budget to 200; identifiers cover contiguous ASCII `[A-Za-z0-9_-]`
//!   and adjacent known placeholders (treated as containing digits) for BOTH ASCII and
//!   Chinese keywords.
//! - Redacted slices and known placeholders consume 0 budget; keywords inside a redacted
//!   slice still reset the budget to 200.
//! - Whether text remains after the last triggering keyword's identifier on a line is
//!   computed independently of redaction: redacted spans or placeholders starting at or
//!   before `ident_end` count as part of the identifier; those starting after count as text.

use regex::{Regex, RegexBuilder};

use crate::redact::generic::has_excluded_key_suffix;
use crate::redact::primitives::{
    ByteMatch, advance_one_char, is_inside_known_placeholder_tag, match_known_placeholder_at,
};
use crate::redact::{RedactError, RedactKind};

const PROXIMITY_BUDGET: usize = 200;

/// Matches ONLY secret keywords themselves (no greedy prefix/suffix capture).
/// `secret[_\-. ]?key` precedes `secret` so both lengths are enumerated at the same start.
const PROXIMITY_KEY_PATTERN: &str = r"(?i)password|passwd|pwd|secret[_\-. ]?key|client[_\-. ]?secret|api[_\-. ]?secret|api[_\-. ]?key|access[_\-. ]?key|private[_\-. ]?key|signing[_\-. ]?key|api[_\-. ]?token|auth[_\-. ]?token|access[_\-. ]?token|refresh[_\-. ]?token|secret|token|credential|bearer|authorization|cookie|密钥|密码|私钥|令牌|口令";

#[derive(Debug, Clone, Copy)]
struct Trigger {
    word_end: usize,
    ident_end: usize,
}

pub(crate) struct CompiledProximityScanner {
    key_regex: Regex,
}

impl CompiledProximityScanner {
    pub(crate) fn compile(size_limit: usize, dfa_size_limit: usize) -> Result<Self, RedactError> {
        let key_regex = RegexBuilder::new(PROXIMITY_KEY_PATTERN)
            .size_limit(size_limit)
            .dfa_size_limit(dfa_size_limit)
            .build()
            .map_err(|_| RedactError::RuleCompileFailed {
                rule: "proximity_key",
            })?;
        Ok(Self { key_regex })
    }

    pub(crate) fn scan(&self, text: &str, out: &mut Vec<ByteMatch>) {
        let triggers = self.collect_triggers(text);
        if triggers.is_empty() {
            return;
        }
        let (mut ti, mut offset, mut carry) = (0usize, 0usize, false);
        for raw_line in text.split('\n') {
            let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
            let (ls, le) = (offset, offset + line.len());
            offset = offset.saturating_add(raw_line.len() + 1);
            if line.chars().all(char::is_whitespace) {
                continue;
            }
            while triggers.get(ti).is_some_and(|t| t.word_end <= ls) {
                ti += 1;
            }
            let t0 = ti;
            while triggers.get(ti).is_some_and(|t| t.word_end <= le) {
                ti += 1;
            }
            let budget = if carry { PROXIMITY_BUDGET } else { 0 };
            let line_trigs = triggers.get(t0..ti).unwrap_or(&[]);
            let emit_start = out.len();
            scan_line_slices(text, ls, le, budget, line_trigs, out);
            let line_emits = out.get(emit_start..).unwrap_or(&[]);
            carry = should_carry_to_next_line(text, le, line_trigs, line_emits);
        }
    }

    /// Enumerate every non-excluded keyword occurrence in $O(N)$ time, sorted by `word_end`.
    /// Identifiers extend across contiguous ASCII `[A-Za-z0-9_-]` and adjacent known
    /// placeholders (which count as digits) for BOTH ASCII and Chinese keywords (M1-182).
    fn collect_triggers(&self, text: &str) -> Vec<Trigger> {
        let (mut triggers, mut cursor) = (Vec::new(), 0usize);
        let mut run = IdentRunCache::default();

        while let Some(m) = self.key_regex.find_at(text, cursor) {
            let (start, end, matched) = (m.start(), m.end(), m.as_str());
            cursor = advance_one_char(text, start);
            if is_inside_known_placeholder_tag(text, start, end) {
                continue;
            }
            if matched.len() > 6
                && matched
                    .get(..6)
                    .is_some_and(|p| p.eq_ignore_ascii_case("secret"))
                && let Some(t) = run.check(text, start, start + 6)
            {
                triggers.push(t);
            }
            if let Some(t) = run.check(text, start, end) {
                triggers.push(t);
            }
        }
        triggers.sort_unstable_by_key(|t| (t.word_end, t.ident_end));
        triggers.dedup_by(|b, a| {
            let same = a.word_end == b.word_end;
            if same {
                a.ident_end = a.ident_end.max(b.ident_end);
            }
            same
        });
        triggers
    }
}

/// Amortized $O(1)$ cache of the maximal `[A-Za-z0-9_-]` + adjacent placeholder run
/// following `kw_end`, shared across both ASCII and Chinese keywords (M1-182).
#[derive(Default)]
struct IdentRunCache {
    run_end: usize,
    last_digit_or_ph: Option<usize>,
    has_excluded_suffix: bool,
}

impl IdentRunCache {
    fn check(&mut self, text: &str, kw_start: usize, kw_end: usize) -> Option<Trigger> {
        let bytes = text.as_bytes();
        let is_ident = |&b: &u8| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-');
        if kw_end > self.run_end {
            let (mut end, mut last_dig) = (kw_end, None);
            while end < text.len() {
                if let Some(ph_end) = match_known_placeholder_at(text, end) {
                    last_dig = Some(end);
                    end = ph_end;
                } else if bytes.get(end).is_some_and(is_ident) {
                    if bytes.get(end).is_some_and(u8::is_ascii_digit) {
                        last_dig = Some(end);
                    }
                    end += 1;
                } else {
                    break;
                }
            }
            let mut start = kw_start;
            while start > 0 && bytes.get(start - 1).is_some_and(is_ident) {
                start -= 1;
            }
            self.run_end = end;
            self.last_digit_or_ph = last_dig;
            self.has_excluded_suffix =
                end > kw_end && text.get(start..end).is_some_and(has_excluded_key_suffix);
        }
        if self.run_end > kw_end
            && self.last_digit_or_ph.is_none_or(|d| d < kw_end)
            && self.has_excluded_suffix
        {
            return None;
        }
        Some(Trigger {
            word_end: kw_end,
            ident_end: self.run_end,
        })
    }
}

/// Advance left-to-right across a single line, updating ONLY `remaining` and emitting hits.
/// Decoupled from next-line carry calculation (M1-180, M1-181).
fn scan_line_slices(
    text: &str,
    line_start: usize,
    line_end: usize,
    mut remaining: usize,
    triggers: &[Trigger],
    out: &mut Vec<ByteMatch>,
) {
    let (mut pos, mut ti) = (line_start, 0usize);

    while pos < line_end {
        if let Some(ph_end) = match_known_placeholder_at(text, pos)
            && ph_end <= line_end
        {
            pos = ph_end;
            while triggers.get(ti).is_some_and(|t| t.word_end <= pos) {
                ti += 1;
            }
            continue;
        }
        let Some(ch) = text.get(pos..line_end).and_then(|s| s.chars().next()) else {
            break;
        };
        if is_slice_delim(ch) {
            let next_pos = pos + ch.len_utf8();
            remaining = remaining.saturating_sub(1);
            while triggers.get(ti).is_some_and(|t| t.word_end <= next_pos) {
                remaining = PROXIMITY_BUDGET;
                ti += 1;
            }
            pos = next_pos;
            continue;
        }

        let (slice_start, slice_end) = (pos, scan_slice_end(text, pos, line_end));
        pos = slice_end;
        let t0 = ti;
        while triggers.get(ti).is_some_and(|t| t.word_end <= slice_end) {
            ti += 1;
        }
        let slice_trigs = triggers.get(t0..ti).unwrap_or(&[]);

        if let Some(emit_s) = evaluate_slice(
            text.get(slice_start..slice_end).unwrap_or(""),
            slice_start,
            remaining > 0,
            slice_trigs,
        ) {
            out.push(ByteMatch {
                start: emit_s,
                end: slice_end,
                kind: RedactKind::GenericSecret,
            });
            // §3.5 (M1-180): Redacted characters consume 0 budget, and ANY trigger inside
            // the slice (even inside the redacted span) resets remaining budget to 200.
            if !slice_trigs.is_empty() {
                remaining = PROXIMITY_BUDGET;
            }
        } else if let Some(&last_t) = slice_trigs.last() {
            remaining = PROXIMITY_BUDGET.saturating_sub(slice_end - last_t.word_end);
        } else {
            remaining = remaining.saturating_sub(slice_end - slice_start);
        }
    }
}

/// Independent check for whether 200 budget carries into the next non-empty line (§3.5, M1-181):
/// true iff the line has at least one trigger AND no alphanumeric text, separated placeholder,
/// or separated redacted span (`start > ident_end`) follows the last trigger's identifier.
fn should_carry_to_next_line(
    text: &str,
    line_end: usize,
    triggers: &[Trigger],
    line_emits: &[ByteMatch],
) -> bool {
    let Some(&last_t) = triggers.last() else {
        return false;
    };
    let ie = last_t.ident_end;
    if line_emits.iter().any(|m| m.start > ie) {
        return false;
    }
    let mut pos = line_emits
        .iter()
        .filter(|m| m.start <= ie)
        .map(|m| m.end)
        .max()
        .unwrap_or(ie)
        .max(ie);
    while pos < line_end {
        if let Some(ph_end) = match_known_placeholder_at(text, pos)
            && ph_end <= line_end
        {
            return false;
        }
        let Some(ch) = text.get(pos..line_end).and_then(|s| s.chars().next()) else {
            break;
        };
        if ch.is_alphanumeric() {
            return false;
        }
        pos += ch.len_utf8();
    }
    true
}

fn scan_slice_end(text: &str, start: usize, line_end: usize) -> usize {
    let bytes = text.as_bytes();
    let mut pos = start;
    while pos < line_end && match_known_placeholder_at(text, pos).is_none() {
        let Some(c) = text.get(pos..line_end).and_then(|s| s.chars().next()) else {
            break;
        };
        if is_slice_delim(c) {
            break;
        }
        pos += c.len_utf8();
    }
    let mut eq_end = pos;
    while eq_end < line_end && bytes.get(eq_end) == Some(&b'=') {
        eq_end += 1;
    }
    if eq_end > pos
        && text
            .get(eq_end..line_end)
            .and_then(|s| s.chars().next())
            .is_none_or(is_slice_delim)
    {
        return eq_end;
    }
    pos
}

/// Every non-ASCII char separates slices, alongside ASCII whitespace and punctuation delimiters.
fn is_slice_delim(ch: char) -> bool {
    !ch.is_ascii() || ch.is_ascii_whitespace() || b"\"'`,;:=()[]{}<>|/\\&?*".contains(&(ch as u8))
}

/// Evaluate the whole slice (when `check_whole`) plus every internal trigger suffix in one
/// $O(L)$ right-to-left pass, returning the leftmost random-looking start offset.
fn evaluate_slice(
    slice: &str,
    slice_start: usize,
    check_whole: bool,
    slice_triggers: &[Trigger],
) -> Option<usize> {
    let bytes = slice.as_bytes();
    let len = bytes.len();
    if len < 12 {
        return None;
    }
    let mut cands: Vec<usize> = Vec::with_capacity(slice_triggers.len() + 1);
    if check_whole {
        cands.push(0);
    }
    for t in slice_triggers {
        let rel = t.word_end.saturating_sub(slice_start);
        if rel > 0 && rel < len && cands.last() != Some(&rel) {
            cands.push(rel);
        }
    }
    let min_cand = *cands.first()?;

    let (mut whole, mut cur_run) = (SuffixStats::new(), SuffixStats::new());
    let (mut completed_hit, mut first_alnum, mut last_alnum_end) = (false, len, 0usize);
    let (mut cand_pos, mut leftmost_hit) = (cands.len(), None);

    for i in (min_cand..len).rev() {
        let b = bytes.get(i).copied().unwrap_or(0);
        whole.push_left(b);
        if b.is_ascii_alphanumeric() {
            if last_alnum_end == 0 {
                last_alnum_end = i + 1;
            }
            first_alnum = i;
            cur_run.push_left(b);
        } else {
            completed_hit |= cur_run.is_random();
            cur_run.clear();
        }
        if cand_pos > 0 && cands.get(cand_pos - 1) == Some(&i) {
            cand_pos -= 1;
            let is_uuid = last_alnum_end.saturating_sub(first_alnum) == 36
                && slice
                    .get(first_alnum..last_alnum_end)
                    .is_some_and(is_standard_uuid);
            if !is_uuid && (whole.is_random() || completed_hit || cur_run.is_random()) {
                leftmost_hit = Some(slice_start + i);
            }
        }
    }
    leftmost_hit
}

#[derive(Default)]
struct SuffixScalar {
    len: usize,
    distinct: usize,
    sum_c_log2_c: f64,
    has_alpha: bool,
    has_digit: bool,
    ad_sw: usize,
    tri_sw: usize,
    left_class: u8,
}

struct SuffixStats {
    counts: [u32; 128],
    touched: Vec<u8>,
    s: SuffixScalar,
}

impl SuffixStats {
    fn new() -> Self {
        Self {
            counts: [0; 128],
            touched: Vec::new(),
            s: SuffixScalar::default(),
        }
    }

    fn push_left(&mut self, b: u8) {
        let idx = usize::from(b & 0x7F);
        if let Some(slot) = self.counts.get_mut(idx) {
            let (old, new) = (*slot, slot.saturating_add(1));
            *slot = new;
            if old == 0 {
                self.s.distinct += 1;
                self.touched.push(b & 0x7F);
            } else {
                let (o, n) = (f64::from(old), f64::from(new));
                self.s.sum_c_log2_c += n * n.log2() - o * o.log2();
            }
        }
        self.s.len += 1;
        let cur = match b {
            b'A'..=b'Z' => 1,
            b'a'..=b'z' => 2,
            b'0'..=b'9' => 3,
            _ => 0,
        };
        self.s.has_alpha |= cur == 1 || cur == 2;
        self.s.has_digit |= cur == 3;
        if cur != 0 && self.s.left_class != 0 && cur != self.s.left_class {
            self.s.tri_sw += 1;
            self.s.ad_sw += usize::from((cur == 3) != (self.s.left_class == 3));
        }
        self.s.left_class = cur;
    }

    fn clear(&mut self) {
        for &b in &self.touched {
            if let Some(slot) = self.counts.get_mut(usize::from(b)) {
                *slot = 0;
            }
        }
        self.touched.clear();
        self.s = SuffixScalar::default();
    }

    fn is_random(&self) -> bool {
        if self.s.len < 12
            || !self.s.has_alpha
            || !self.s.has_digit
            || self.s.distinct < 6
            || (self.s.ad_sw < 3 && self.s.tri_sw.saturating_mul(2) < self.s.len)
        {
            return false;
        }
        let len_f = f64::from(u32::try_from(self.s.len).unwrap_or(u32::MAX));
        let h_approx = len_f.log2() - self.s.sum_c_log2_c / len_f;
        if h_approx >= 3.0 + 1e-6 {
            return true;
        }
        if h_approx < 3.0 - 1e-6 {
            return false;
        }
        let mut exact_h = 0.0;
        for &b in &self.touched {
            if let Some(&c) = self.counts.get(usize::from(b))
                && c > 0
            {
                let p = f64::from(c) / len_f;
                exact_h -= p * p.log2();
            }
        }
        exact_h >= 3.0
    }
}

fn is_standard_uuid(s: &str) -> bool {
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
