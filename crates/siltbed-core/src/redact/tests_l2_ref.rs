//! Independent literal reference implementation of Layer 2 proximity fallback (§3.5)
//! and 50,000-case differential test against `proximity::CompiledProximityScanner`.
//!
//! Deliberately shares ZERO scanning, keyword, suffix, placeholder, entropy, or budget
//! logic with `proximity.rs` (or `generic.rs` / `primitives.rs`).

use std::time::Instant;

use super::proximity::CompiledProximityScanner;
use super::spans::merge_byte_matches;
use super::{DEFAULT_REGEX_DFA_SIZE_LIMIT, DEFAULT_REGEX_SIZE_LIMIT};

const REF_BUDGET: usize = 200;

const REF_COMPOUND_ASCII_KWS: &[(&str, &str)] = &[
    ("secret", "key"),
    ("client", "secret"),
    ("api", "secret"),
    ("api", "key"),
    ("access", "key"),
    ("private", "key"),
    ("signing", "key"),
    ("api", "token"),
    ("auth", "token"),
    ("access", "token"),
    ("refresh", "token"),
];

const REF_SINGLE_ASCII_KWS: &[&str] = &[
    "password",
    "passwd",
    "pwd",
    "secret",
    "token",
    "credential",
    "bearer",
    "authorization",
    "cookie",
];

const REF_ZH_KWS: &[&str] = &["密钥", "密码", "私钥", "令牌", "口令"];

const REF_EXCLUDED_SUFFIXES: &[&str] = &[
    "url", "uri", "file", "path", "dir", "count", "limit", "type", "name", "id", "env", "var",
    "expires", "ttl",
];

const REF_KNOWN_PLACEHOLDERS: &[&str] = &[
    "[REDACTED:pem_private_key]",
    "[REDACTED:anthropic_key]",
    "[REDACTED:openai_key]",
    "[REDACTED:aws_access_key]",
    "[REDACTED:github_token]",
    "[REDACTED:gitlab_token]",
    "[REDACTED:google_api_key]",
    "[REDACTED:slack_token]",
    "[REDACTED:stripe_key]",
    "[REDACTED:npm_token]",
    "[REDACTED:jwt]",
    "[REDACTED:auth_header]",
    "[REDACTED:url_credentials]",
    "[REDACTED:generic_secret]",
];

#[derive(Clone, Copy)]
struct RefTrigger {
    word_end: usize,
    ident_end: usize,
}

fn ref_match_placeholder(text: &str, pos: usize) -> Option<usize> {
    let tail = text.get(pos..)?;
    if !tail.starts_with("[REDACTED:") {
        return None;
    }
    for &ph in REF_KNOWN_PLACEHOLDERS {
        if tail.starts_with(ph) {
            return Some(pos + ph.len());
        }
    }
    None
}

fn ref_placeholder_ranges(text: &str) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut pos = 0usize;
    while pos < text.len() {
        if let Some(end) = ref_match_placeholder(text, pos) {
            ranges.push((pos, end));
            pos = end;
        } else if let Some(ch) = text.get(pos..).and_then(|s| s.chars().next()) {
            pos += ch.len_utf8();
        } else {
            break;
        }
    }
    ranges
}

fn ref_is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn ref_has_excluded_suffix(ident: &str) -> bool {
    let Some(last_seg) = ident
        .rsplit(['_', '-', '.', '/', ' '])
        .find(|s| !s.is_empty())
    else {
        return false;
    };
    let bytes = last_seg.as_bytes();
    let mut idx = bytes.len();
    if bytes.last().is_some_and(u8::is_ascii_lowercase) {
        while idx > 0 && bytes[idx - 1].is_ascii_lowercase() {
            idx -= 1;
        }
        if idx > 0 && bytes[idx - 1].is_ascii_uppercase() {
            idx -= 1;
        }
    } else if bytes.last().is_some_and(u8::is_ascii_uppercase) {
        while idx > 0 && bytes[idx - 1].is_ascii_uppercase() {
            idx -= 1;
        }
    } else {
        return false;
    }
    let word = &last_seg[idx..];
    REF_EXCLUDED_SUFFIXES
        .iter()
        .any(|&ex| word.eq_ignore_ascii_case(ex))
}

fn ref_collect_triggers(text: &str) -> Vec<RefTrigger> {
    let ph_ranges = ref_placeholder_ranges(text);
    let inside_ph = |s: usize, e: usize| ph_ranges.iter().any(|&(ps, pe)| s >= ps && e <= pe);
    let bytes = text.as_bytes();
    let mut out: Vec<RefTrigger> = Vec::new();

    let mut try_push = |kw_start: usize, kw_end: usize| {
        if inside_ph(kw_start, kw_end) {
            return;
        }
        let mut ident_end = kw_end;
        let mut trailing_has_digit_or_ph = false;
        while ident_end < text.len() {
            if let Some(pe) = ref_match_placeholder(text, ident_end) {
                trailing_has_digit_or_ph = true;
                ident_end = pe;
            } else if ref_is_ident_byte(bytes[ident_end]) {
                if bytes[ident_end].is_ascii_digit() {
                    trailing_has_digit_or_ph = true;
                }
                ident_end += 1;
            } else {
                break;
            }
        }
        let mut full_start = kw_start;
        while full_start > 0 && ref_is_ident_byte(bytes[full_start - 1]) {
            full_start -= 1;
        }
        if ident_end > kw_end
            && !trailing_has_digit_or_ph
            && ref_has_excluded_suffix(&text[full_start..ident_end])
        {
            return;
        }
        out.push(RefTrigger {
            word_end: kw_end,
            ident_end,
        });
    };

    for (pos, _) in text.char_indices() {
        let tail = &text[pos..];
        for &(w1, w2) in REF_COMPOUND_ASCII_KWS {
            if tail.len() >= w1.len() + w2.len()
                && tail
                    .get(..w1.len())
                    .is_some_and(|p| p.eq_ignore_ascii_case(w1))
            {
                let after1 = &tail[w1.len()..];
                if after1
                    .get(..w2.len())
                    .is_some_and(|p| p.eq_ignore_ascii_case(w2))
                {
                    try_push(pos, pos + w1.len() + w2.len());
                } else if let Some(&sep) = after1.as_bytes().first()
                    && matches!(sep, b'_' | b'-' | b'.' | b' ')
                    && after1
                        .get(1..1 + w2.len())
                        .is_some_and(|p| p.eq_ignore_ascii_case(w2))
                {
                    try_push(pos, pos + w1.len() + 1 + w2.len());
                }
            }
        }
        for &kw in REF_SINGLE_ASCII_KWS {
            if tail
                .get(..kw.len())
                .is_some_and(|p| p.eq_ignore_ascii_case(kw))
            {
                try_push(pos, pos + kw.len());
            }
        }
        for &zh in REF_ZH_KWS {
            if tail.starts_with(zh) {
                try_push(pos, pos + zh.len());
            }
        }
    }

    out.sort_unstable_by_key(|t| (t.word_end, t.ident_end));
    out.dedup_by(|b, a| {
        let same = a.word_end == b.word_end;
        if same {
            a.ident_end = a.ident_end.max(b.ident_end);
        }
        same
    });
    out
}

fn ref_is_delim(ch: char) -> bool {
    !ch.is_ascii()
        || ch.is_ascii_whitespace()
        || matches!(
            ch,
            '"' | '\''
                | '`'
                | ','
                | ';'
                | ':'
                | '='
                | '('
                | ')'
                | '['
                | ']'
                | '{'
                | '}'
                | '<'
                | '>'
                | '|'
                | '/'
                | '\\'
                | '&'
                | '?'
                | '*'
        )
}

fn ref_is_uuid(s: &str) -> bool {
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

fn ref_looks_random(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() < 12 {
        return false;
    }
    let mut counts = [0u32; 256];
    let (mut has_a, mut has_d, mut ad_sw, mut tri_sw, mut prev) =
        (false, false, 0usize, 0usize, 0u8);
    for &b in bytes {
        counts[usize::from(b)] += 1;
        let cur = if b.is_ascii_uppercase() {
            has_a = true;
            1
        } else if b.is_ascii_lowercase() {
            has_a = true;
            2
        } else if b.is_ascii_digit() {
            has_d = true;
            3
        } else {
            0
        };
        if prev != 0 && cur != 0 && prev != cur {
            tri_sw += 1;
            if (prev == 3) != (cur == 3) {
                ad_sw += 1;
            }
        }
        prev = cur;
    }
    if !has_a || !has_d || (ad_sw < 3 && tri_sw * 2 < bytes.len()) {
        return false;
    }
    let total = f64::from(u32::try_from(bytes.len()).expect("ref slice len fits u32"));
    let (mut distinct, mut entropy) = (0usize, 0.0);
    for c in counts {
        if c > 0 {
            distinct += 1;
            let p = f64::from(c) / total;
            entropy -= p * p.log2();
        }
    }
    distinct >= 6 && entropy >= 3.0
}

fn ref_slice_holds_secret(sub: &str) -> bool {
    if ref_is_uuid(sub.trim_matches(|c: char| !c.is_ascii_alphanumeric())) {
        return false;
    }
    ref_looks_random(sub)
        || sub
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(ref_looks_random)
}

fn ref_scan_line(
    text: &str,
    ls: usize,
    le: usize,
    mut rem: usize,
    trigs: &[RefTrigger],
    out: &mut Vec<(usize, usize)>,
) -> bool {
    let emit_start = out.len();
    let mut pos = ls;
    while pos < le {
        if let Some(pe) = ref_match_placeholder(text, pos)
            && pe <= le
        {
            pos = pe;
            continue;
        }
        let ch = text[pos..le].chars().next().expect("char at pos");
        if ref_is_delim(ch) {
            let next_pos = pos + ch.len_utf8();
            rem = rem.saturating_sub(1);
            if trigs.iter().any(|t| t.word_end == next_pos) {
                rem = REF_BUDGET;
            }
            pos = next_pos;
            continue;
        }
        let s_start = pos;
        while pos < le && ref_match_placeholder(text, pos).is_none() {
            let c = text[pos..le].chars().next().expect("char in slice");
            if ref_is_delim(c) {
                break;
            }
            pos += c.len_utf8();
        }
        let mut s_end = pos;
        let mut eq = s_end;
        while eq < le && text.as_bytes()[eq] == b'=' {
            eq += 1;
        }
        if eq > s_end && text[eq..le].chars().next().is_none_or(ref_is_delim) {
            (s_end, pos) = (eq, eq);
        }

        let mut cands = Vec::new();
        if rem > 0 {
            cands.push(s_start);
        }
        for t in trigs {
            if t.word_end > s_start && t.word_end < s_end {
                cands.push(t.word_end);
            }
        }
        let hit = cands
            .into_iter()
            .find(|&c| ref_slice_holds_secret(&text[c..s_end]));

        if let Some(emit_s) = hit {
            out.push((emit_s, s_end));
            if trigs
                .iter()
                .any(|t| t.word_end > s_start && t.word_end <= s_end)
            {
                rem = REF_BUDGET;
            }
        } else {
            // Literal character-by-character budget stepping for unredacted slice.
            for idx in s_start..s_end {
                rem = rem.saturating_sub(1);
                if trigs.iter().any(|t| t.word_end == idx + 1) {
                    rem = REF_BUDGET;
                }
            }
        }
    }

    let Some(last_t) = trigs.last() else {
        return false;
    };
    let ie = last_t.ident_end;
    let line_emits = &out[emit_start..];
    if line_emits.iter().any(|&(ms, _)| ms > ie) {
        return false;
    }
    let mut scan = line_emits
        .iter()
        .filter(|&&(ms, _)| ms <= ie)
        .map(|&(_, me)| me)
        .max()
        .unwrap_or(ie)
        .max(ie);
    while scan < le {
        if let Some(pe) = ref_match_placeholder(text, scan)
            && pe <= le
        {
            return false;
        }
        let c = text[scan..le].chars().next().expect("char after ident");
        if c.is_alphanumeric() {
            return false;
        }
        scan += c.len_utf8();
    }
    true
}

fn ref_scan_layer2(text: &str) -> Vec<(usize, usize)> {
    let trigs = ref_collect_triggers(text);
    if trigs.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let (mut offset, mut carry) = (0usize, false);
    for raw in text.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        let (ls, le) = (offset, offset + line.len());
        offset += raw.len() + 1;
        if line.chars().all(char::is_whitespace) {
            continue;
        }
        let line_trigs: Vec<RefTrigger> = trigs
            .iter()
            .copied()
            .filter(|t| t.word_end > ls && t.word_end <= le)
            .collect();
        let start_rem = if carry { REF_BUDGET } else { 0 };
        carry = ref_scan_line(text, ls, le, start_rem, &line_trigs, &mut out);
    }
    out
}

fn to_char_spans(text: &str, byte_spans: &[(usize, usize)]) -> Vec<(usize, usize)> {
    let mut byte_to_char = vec![0usize; text.len() + 1];
    let mut cidx = 0usize;
    for (bidx, _) in text.char_indices() {
        byte_to_char[bidx] = cidx;
        cidx += 1;
    }
    byte_to_char[text.len()] = cidx;
    byte_spans
        .iter()
        .map(|&(s, e)| (byte_to_char[s], byte_to_char[e]))
        .collect()
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn usize(&mut self, n: usize) -> usize {
        usize::try_from(self.next() % (n as u64)).unwrap_or(0)
    }
    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.usize(items.len())]
    }
}

fn gen_rand_tok(rng: &mut Rng) -> String {
    const ALPHA: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    loop {
        let len = 12 + rng.usize(13);
        let mut tok = String::with_capacity(len);
        for _ in 0..len {
            tok.push(char::from(*rng.pick(ALPHA)));
        }
        if ref_looks_random(&tok) {
            return tok;
        }
    }
}

#[derive(Default, Debug)]
struct DiffStats {
    multi_kw_slice: usize,
    budget_near_hit: usize,
    budget_near_miss: usize,
    placeholder_hits: usize,
    crlf_blank_carry: usize,
    excl_no_digit_skip: usize,
    excl_with_digit_hit: usize,
    zh_ident_carry: usize,
    zh_excl_skip: usize,
    ident_tail_carry: usize,
    glued_symbol_hit: usize,
    redacted_kw_reset_hit: usize,
}

impl DiffStats {
    fn merge(&mut self, o: &Self) {
        self.multi_kw_slice += o.multi_kw_slice;
        self.budget_near_hit += o.budget_near_hit;
        self.budget_near_miss += o.budget_near_miss;
        self.placeholder_hits += o.placeholder_hits;
        self.crlf_blank_carry += o.crlf_blank_carry;
        self.excl_no_digit_skip += o.excl_no_digit_skip;
        self.excl_with_digit_hit += o.excl_with_digit_hit;
        self.zh_ident_carry += o.zh_ident_carry;
        self.zh_excl_skip += o.zh_excl_skip;
        self.ident_tail_carry += o.ident_tail_carry;
        self.glued_symbol_hit += o.glued_symbol_hit;
        self.redacted_kw_reset_hit += o.redacted_kw_reset_hit;
    }
}

fn gen_diff_case(rng: &mut Rng, cat: usize) -> String {
    let kws: &[&str] = &[
        "token",
        "secret",
        "password",
        "pwd",
        "api_key",
        "api key",
        "secret_key",
        "cookie",
        "bearer",
        "密码",
        "密钥",
        "令牌",
    ];
    let phs: &[&str] = &[
        "[REDACTED:jwt]",
        "[REDACTED:generic_secret]",
        "[REDACTED:github_token]",
        "[REDACTED:auth_header]",
    ];
    let excls: &[&str] = &["_count", "_url", "Url", "-path", "_id", "_env", "Name"];
    let syms: &[&str] = &["@h", "!x", ".com", "-tail", "~1", "#a", "=="];
    let (s1, s2) = (gen_rand_tok(rng), gen_rand_tok(rng));

    match cat {
        // 0: Multiple keywords inside one slice (including embedded PwD/token).
        0 => format!("{}-{s1}-{} {}", rng.pick(kws), rng.pick(kws), s2),
        // 1: Near budget boundary (190..=205 ordinary chars) + optional placeholders.
        1 => {
            let n = 190 + rng.usize(16);
            let pad = " ".repeat(n);
            if rng.usize(2) == 0 {
                format!("{}{pad}{s1}", rng.pick(kws))
            } else {
                let half = n / 2;
                format!(
                    "{}{}{}{}{s1}",
                    rng.pick(kws),
                    " ".repeat(half),
                    rng.pick(phs),
                    " ".repeat(n - half)
                )
            }
        }
        // 2: Placeholders adjacent to or separated from identifier + newline.
        2 => {
            let sep = if rng.usize(2) == 0 { "" } else { " " };
            let nl = if rng.usize(2) == 0 {
                "\r\n\t\r\n"
            } else {
                "\n\n"
            };
            format!("{}{sep}{}{nl}{s1}", rng.pick(kws), rng.pick(phs))
        }
        // 3: CRLF + blank whitespace lines carry.
        3 => format!("{}_v2:\r\n  \r\n\t\r\n{s1}", rng.pick(kws)),
        // 4: Excluded suffix WITHOUT digits.
        4 => format!("token{} | {s1}", rng.pick(excls)),
        // 5: Excluded suffix WITH digits or adjacent placeholder.
        5 => {
            if rng.usize(2) == 0 {
                format!("token-{s1}{}", rng.pick(excls))
            } else {
                format!("token{}{} {s1}", rng.pick(phs), rng.pick(excls))
            }
        }
        // 6: Chinese keyword + ASCII identifier + newline carry.
        6 => format!("密码_v{}:\r\n\r\n{s1}", 1 + rng.usize(9)),
        // 7: Chinese keyword + excluded suffix without digits.
        7 => format!("密码{}:\r\n\r\n{s1}", rng.pick(excls)),
        // 8: Identifier tail redacted followed by newline (M1-181).
        8 => {
            let nl = if rng.usize(2) == 0 {
                "\r\n\t\r\n"
            } else {
                "\n\n"
            };
            format!("token-{s1}{nl}{s2}")
        }
        // 9: Glued ASCII symbols diluting whole-slice density.
        9 => format!("{} | {s1}{} {s2}", rng.pick(kws), rng.pick(syms)),
        // 10: Redacted whole slice containing internal keyword resetting budget (M1-180).
        10 => {
            let pad = " ".repeat(195 + rng.usize(6));
            format!("token{pad}secret-{s1} {s2}")
        }
        // 11: Mixed multi-line + UUID + embedded keywords + placeholders.
        _ => {
            let uuid = "550e8400-e29b-41d4-a716-446655440000";
            format!(
                "{} {uuid} {} secret{s1}\r\n\r\n{} {s2}",
                rng.pick(kws),
                rng.pick(phs),
                rng.pick(kws)
            )
        }
    }
}

fn run_diff_shard(scanner: &CompiledProximityScanner, seed: u64, count: usize) -> DiffStats {
    let mut rng = Rng(seed);
    let mut stats = DiffStats::default();
    let mut prod_raw = Vec::new();

    for i in 0..count {
        let cat = i % 12;
        let input = gen_diff_case(&mut rng, cat);

        prod_raw.clear();
        scanner.scan(&input, &mut prod_raw);
        let prod_bytes: Vec<(usize, usize)> = merge_byte_matches(prod_raw.clone())
            .into_iter()
            .map(|m| (m.start, m.end))
            .collect();
        let ref_bytes = ref_scan_layer2(&input);

        let prod_chars = to_char_spans(&input, &prod_bytes);
        let ref_chars = to_char_spans(&input, &ref_bytes);
        assert_eq!(
            prod_chars, ref_chars,
            "Layer 2 ref mismatch on seed={seed:#x} cat={cat} i={i}: input={input:?}\nprod={prod_bytes:?}\nref={ref_bytes:?}"
        );
        assert_eq!(prod_bytes, ref_bytes);

        let n = ref_chars.len();
        match cat {
            0 if n > 0 => stats.multi_kw_slice += 1,
            1 if n > 0 => stats.budget_near_hit += 1,
            1 => stats.budget_near_miss += 1,
            2 if n > 0 => stats.placeholder_hits += 1,
            3 if n > 0 => stats.crlf_blank_carry += 1,
            4 if n == 0 => stats.excl_no_digit_skip += 1,
            5 if n > 0 => stats.excl_with_digit_hit += 1,
            6 if n > 0 => stats.zh_ident_carry += 1,
            7 if n == 0 => stats.zh_excl_skip += 1,
            8 if n >= 2 => stats.ident_tail_carry += 1,
            9 if n > 0 => stats.glued_symbol_hit += 1,
            10 if n >= 2 => stats.redacted_kw_reset_hit += 1,
            _ => {}
        }
    }
    stats
}

#[test]
fn r9_layer2_reference_differential_50000_cases_exact_span_match() {
    let scanner =
        CompiledProximityScanner::compile(DEFAULT_REGEX_SIZE_LIMIT, DEFAULT_REGEX_DFA_SIZE_LIMIT)
            .expect("compile proximity scanner");

    let shards: usize = 8;
    let per_shard: usize = 6_250; // 8 * 6,250 = 50,000 cases
    let t0 = Instant::now();
    let total = std::thread::scope(|s| {
        let handles: Vec<_> = (0..shards)
            .map(|idx| {
                let sc = &scanner;
                let seed = 0x5117_BED9_0000_0001_u64
                    .wrapping_add((idx as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15));
                s.spawn(move || run_diff_shard(sc, seed, per_shard))
            })
            .collect();
        let mut agg = DiffStats::default();
        for h in handles {
            agg.merge(&h.join().expect("diff shard panicked"));
        }
        agg
    });

    println!(
        "Layer 2 reference differential test: {} cases matched 100% in {:.2}s; stats={total:?}",
        shards * per_shard,
        t0.elapsed().as_secs_f64()
    );

    assert!(total.multi_kw_slice > 0, "multi_kw_slice == 0");
    assert!(total.budget_near_hit > 0, "budget_near_hit == 0");
    assert!(total.budget_near_miss > 0, "budget_near_miss == 0");
    assert!(total.placeholder_hits > 0, "placeholder_hits == 0");
    assert!(total.crlf_blank_carry > 0, "crlf_blank_carry == 0");
    assert!(total.excl_no_digit_skip > 0, "excl_no_digit_skip == 0");
    assert!(total.excl_with_digit_hit > 0, "excl_with_digit_hit == 0");
    assert!(total.zh_ident_carry > 0, "zh_ident_carry == 0");
    assert!(total.zh_excl_skip > 0, "zh_excl_skip == 0");
    assert!(total.ident_tail_carry > 0, "ident_tail_carry == 0");
    assert!(total.glued_symbol_hit > 0, "glued_symbol_hit == 0");
    assert!(
        total.redacted_kw_reset_hit > 0,
        "redacted_kw_reset_hit == 0"
    );
}
