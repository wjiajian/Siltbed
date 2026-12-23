//! Round-7 redaction regression tests (M1-141, M1-143..M1-154), E1 100,000-case
//! property test, E3 independent rule-table & threshold boundary tests, and E4
//! large-input generous-ceiling performance tests.

use std::fmt::Write as _;
use std::time::{Duration, Instant};

use super::*;

struct XorShift64(u64);

impl XorShift64 {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn next_usize(&mut self, bound: usize) -> usize {
        usize::try_from(self.next_u64() % (bound as u64)).unwrap_or(0)
    }
}

/// Independent test-side implementation of §3.5's "looks like a random string" predicate.
fn spec_looks_random(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() < 12 {
        return false;
    }
    let mut counts = [0u32; 256];
    let mut has_alpha = false;
    let mut has_digit = false;
    let mut alpha_digit_sw: usize = 0;
    let mut tri_sw: usize = 0;
    let mut prev: u8 = 0;
    for &b in bytes {
        counts[usize::from(b)] += 1;
        let cur = if b.is_ascii_uppercase() {
            has_alpha = true;
            1
        } else if b.is_ascii_lowercase() {
            has_alpha = true;
            2
        } else if b.is_ascii_digit() {
            has_digit = true;
            3
        } else {
            0
        };
        if prev != 0 && cur != 0 && prev != cur {
            tri_sw += 1;
            if (prev == 3) != (cur == 3) {
                alpha_digit_sw += 1;
            }
        }
        prev = cur;
    }
    if !has_alpha || !has_digit {
        return false;
    }
    let mut distinct: usize = 0;
    let mut entropy = 0.0;
    let total = f64::from(u32::try_from(bytes.len()).expect("test token len fits u32"));
    for c in counts {
        if c > 0 {
            distinct += 1;
            let p = f64::from(c) / total;
            entropy -= p * p.log2();
        }
    }
    distinct >= 6 && entropy >= 3.0 && (alpha_digit_sw >= 3 || tri_sw * 2 >= bytes.len())
}

fn gen_random_secret(rng: &mut XorShift64) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    loop {
        let len = 12 + rng.next_usize(53); // 12..=64
        let mut s = String::with_capacity(len);
        for _ in 0..len {
            let b = ALPHABET[rng.next_usize(ALPHABET.len())];
            s.push(char::from(b));
        }
        if spec_looks_random(&s) {
            return s;
        }
    }
}

fn contains_any_8char_sub(haystack: &str, secret: &str) -> bool {
    let bytes = secret.as_bytes();
    if bytes.len() < 8 {
        return haystack.contains(secret);
    }
    for i in 0..=bytes.len() - 8 {
        if let Some(sub) = secret.get(i..i + 8)
            && haystack.contains(sub)
        {
            return true;
        }
    }
    false
}

// ============================================================================
// Round-7 explicit regression tests: M1-141, M1-143..M1-154
// ============================================================================

#[test]
fn m1_143_output_expansion_past_limit_returns_distinct_output_too_large_on_first_call() {
    let cfg = RedactorConfig {
        max_input_bytes: 256,
        ..RedactorConfig::default()
    };
    let input = "Authorization: Basic a\n".repeat(10); // 230 bytes <= 256, expands to 440 bytes > 256
    assert!(input.len() <= 256);
    let err = redact_with_config(&input, cfg).unwrap_err();
    assert!(
        matches!(err, RedactError::OutputTooLarge { actual, max } if actual > 256 && max == 256),
        "expected OutputTooLarge, got {err:?}"
    );
    // InputTooLarge remains distinct.
    let err_in = redact_with_config(&"a".repeat(300), cfg).unwrap_err();
    assert!(matches!(
        err_in,
        RedactError::InputTooLarge {
            actual: 300,
            max: 256
        }
    ));
}

#[test]
fn m1_144_jwt_empty_json_payload_and_short_segments_redact() {
    let sig = "A".repeat(43);
    let jwt_empty_obj = format!("eyJhbGciOiJIUzI1NiJ9.e30.{sig}");
    let jwt_short_sig = "eyJhbGciOiJIUzI1NiJ9.e30.x";
    for jwt in [jwt_empty_obj.as_str(), jwt_short_sig] {
        let input = format!("tok {jwt} end");
        let r1 = redact(&input).unwrap();
        assert_eq!(r1.text, "tok [REDACTED:jwt] end", "missed {jwt}");
        assert_eq!(redact(&r1.text).unwrap().text, r1.text);
    }
    // Empty segment is NOT a valid 3-segment JWT.
    assert_eq!(
        redact("eyJhbGciOiJIUzI1NiJ9..AAA").unwrap().text,
        "eyJhbGciOiJIUzI1NiJ9..AAA"
    );
}

#[test]
fn m1_145_m1_146_quoted_bearer_nested_auth_and_base64_padded_negotiate() {
    let s = ["Q7tB", "4eK9wL3s"].concat();
    let padded = ["Q7tB4e", "K9wA=="].concat();
    let cases = [
        ("bearer_dq", format!("Bearer \"{s}\""), s.as_str()),
        ("bearer_cn_q", format!("Bearer “{s}”"), s.as_str()),
        (
            "auth_nested_basic",
            "Authorization: \"Basic 'fake'\"".into(),
            "fake",
        ),
        (
            "auth_nested_bearer_bs",
            format!("Authorization: \"Bearer \\\"{s}\\\"\""),
            s.as_str(),
        ),
        (
            "auth_negotiate_b64_pad",
            format!("Authorization: Negotiate {padded}"),
            padded.as_str(),
        ),
    ];
    for (name, input, forbidden) in cases {
        let r1 = redact(&input).unwrap();
        assert!(
            !r1.text.contains(forbidden),
            "{name} leaked {forbidden:?}: {input:?} -> {:?}",
            r1.text
        );
        assert_eq!(redact(&r1.text).unwrap().text, r1.text);
    }
    assert_eq!(
        redact(&format!("Authorization: Negotiate {padded}"))
            .unwrap()
            .text,
        "Authorization: [REDACTED:auth_header]"
    );
}

#[test]
fn m1_148_curl_direct_line_continuation_and_multiline_single_quotes() {
    let c1 = ["curl\\\n --user \"a:", "pw\""].concat();
    let r1 = redact(&c1).unwrap();
    assert_eq!(r1.text, "curl\\\n --user \"[REDACTED:auth_header]\"");
    assert_eq!(redact(&r1.text).unwrap().text, r1.text);

    let c2 = ["curl -u test:'p\\\n", "q'"].concat();
    let r2 = redact(&c2).unwrap();
    assert_eq!(r2.text, "curl -u [REDACTED:auth_header]");
    assert!(!r2.text.contains('q'));
    assert_eq!(redact(&r2.text).unwrap().text, r2.text);

    let c3 = ["curl -u 'dev:", "line1\nline2' https://example.com"].concat();
    let r3 = redact(&c3).unwrap();
    assert_eq!(
        r3.text,
        "curl -u '[REDACTED:auth_header]' https://example.com"
    );
    assert_eq!(redact(&r3.text).unwrap().text, r3.text);
}

#[test]
fn m1_149_m1_150_m1_151_m1_152_m1_153_m1_154_generic_and_layer2_regressions() {
    let s = ["Q7tB", "4eK9wL3s"].concat();
    let non_rand = ["correcthorse", "battery"].concat();
    let b_pw1 = ["Rb9@]", "xe7Vw42k"].concat();
    let b_pw2 = ["Rb9@xe7Vw42k", "]Tail"].concat();
    let num_pw = ["012345", "678901"].concat();

    let leaks = [
        // M1-149: Chinese CLI `--` flags (both random and non-random passwords!)
        ("zh_cli_pw_rand", format!("--密码 {s}"), s.as_str()),
        (
            "zh_cli_pw_nonrand",
            format!("--密码 {non_rand}"),
            non_rand.as_str(),
        ),
        ("zh_cli_kl", format!("--口令 {s}"), s.as_str()),
        ("zh_cli_tk", format!("--令牌 {s}"), s.as_str()),
        // M1-150: Type annotations + emphasis + separators
        (
            "m150_ref_bold",
            format!("pwd: &str = **\"{s}\"**"),
            s.as_str(),
        ),
        (
            "m150_str_bold",
            format!("pwd: string = **\"{s}\"**"),
            s.as_str(),
        ),
        (
            "m150_zh_combo",
            format!("**密码（副本）: string =** {s}"),
            s.as_str(),
        ),
        ("m150_fw_eq", format!("pwd: string ＝ \"{s}\""), s.as_str()),
        ("m150_arrow", format!("pwd: &str => \"{s}\""), s.as_str()),
        ("m150_under_em", format!("密码： __\"{s}\"__"), s.as_str()),
        // M1-151: Compact assignments with emphasis / paren on next key
        (
            "m151_bold_next",
            format!("token=1,**pwd**: \"{s}\""),
            s.as_str(),
        ),
        (
            "m151_bold_paren_next",
            format!("token=0,**pwd**(dev): \"{s}\""),
            s.as_str(),
        ),
        (
            "m151_pw_bold_next",
            format!("pwd=abc,**password**: \"{s}\""),
            s.as_str(),
        ),
        // M1-152: Unquoted password containing ASCII closing brackets
        ("m152_mid_rbracket", format!("pwd={b_pw1}"), b_pw1.as_str()),
        ("m152_tail_rbracket", format!("pwd={b_pw2}"), "Tail"),
        // M1-154: Numeric password inside function call
        (
            "m154_numeric_fn_pw",
            format!("password=f(\"{num_pw}\")"),
            num_pw.as_str(),
        ),
    ];
    for (name, input, forbidden) in leaks {
        let r1 = redact(&input).unwrap();
        assert!(
            !r1.text.contains(forbidden),
            "{name} leaked {forbidden:?}: {input:?} -> {:?}",
            r1.text
        );
        assert_eq!(redact(&r1.text).unwrap().text, r1.text);
    }

    // M1-152 negative control: closing bracket before whitespace/EOF/comma/quote stops cleanly.
    assert_eq!(
        redact(&format!("(pwd={s})")).unwrap().text,
        "(pwd=[REDACTED:generic_secret])"
    );

    // M1-153: Quoted digit-free dotted ident & safe fs paths are exempt just like unquoted.
    for safe in [
        "password=\"config.auth.secret\"",
        "password=\"/var/lib/system/private.txt\"",
        "password=config.auth.secret",
        "password=/var/lib/system/private.txt",
        // M1-154 non-password numeric fn arg still exempt (non-password requires letter + digit)
        "token=f(\"012345678901\")",
    ] {
        let r = redact(safe).unwrap();
        assert_eq!(r.text, safe, "M1-153/154 false positive on {safe}");
    }
}

#[test]
fn r7_layer2_proximity_200_char_budget_next_line_and_uuid_exclusion() {
    let s = ["Q7tB", "4eK9wL3s"].concat();

    // Next non-empty line when key line has no trailing text.
    let next_line = format!("password:\n\n  {s}\nother_line");
    let r_nl = redact(&next_line).unwrap();
    assert_eq!(
        r_nl.text,
        "password:\n\n  [REDACTED:generic_secret]\nother_line"
    );
    assert_eq!(redact(&r_nl.text).unwrap().text, r_nl.text);

    // Placeholders do NOT count toward the 200-char proximity budget.
    let phs = "[REDACTED:jwt]".repeat(25); // 350 bytes of placeholders = 0 ordinary chars
    let with_ph = format!("token | {phs} | {s}");
    let r_ph = redact(&with_ph).unwrap();
    assert!(!r_ph.text.contains(&s));
    assert_eq!(redact(&r_ph.text).unwrap().text, r_ph.text);

    // Beyond 200 ordinary chars on same line -> NOT redacted by Layer 2.
    let pad_205 = "a ".repeat(103); // 206 ordinary chars
    let far = format!("token | {pad_205}{s}");
    assert_eq!(redact(&far).unwrap().text, far);

    // Standard UUID (8-4-4-4-12) is explicitly excluded from Layer 2.
    let uuid_line = "token | 550e8400-e29b-41d4-a716-446655440000 | done";
    assert_eq!(redact(uuid_line).unwrap().text, uuid_line);
    let uuid_dot = "token row 550e8400-e29b-41d4-a716-44665544ab00.";
    assert_eq!(redact(uuid_dot).unwrap().text, uuid_dot);

    // A plural / suffixed key name followed by a newline still reaches the next line, and a
    // secret glued to the key word is not swallowed into the key name.
    for text in [
        format!("tokens:\n  - {s}"),
        format!("credentials\n{s}"),
        format!("token-{s}"),
        format!("secret_{s}"),
    ] {
        assert!(!redact(&text).unwrap().text.contains(&s), "{text:?}");
    }

    // Markdown table + pipe + random secret caught by Layer 2.
    let md_tbl = format!("| password | {s} |");
    assert_eq!(
        redact(&md_tbl).unwrap().text,
        "| password | [REDACTED:generic_secret] |"
    );
}

// ============================================================================
// E1: >= 100,000-case property test for redaction (parallelized, deterministic)
// ============================================================================

const E1_KEYS: &[&str] = &[
    "password",
    "passwd",
    "pwd",
    "secret_key",
    "secret-key",
    "secret.key",
    "secret key",
    "client_secret",
    "client-secret",
    "api_secret",
    "api_key",
    "api-key",
    "api.key",
    "API key",
    "X-Api-Key",
    "x-goog-api-key",
    "access_key",
    "access-key",
    "access key",
    "private_key",
    "private-key",
    "private key",
    "signing_key",
    "api_token",
    "auth_token",
    "access_token",
    "refresh_token",
    "secret",
    "token",
    "credential",
    "bearer",
    "Authorization",
    "Proxy-Authorization",
    "Cookie",
    "Set-Cookie",
    "--password",
    "--api-key",
    "--密码",
    "--令牌",
    "密钥",
    "密码",
    "私钥",
    "令牌",
    "口令",
    "API密钥",
    "数据库密码",
];

const E1_PRE_DECORS: &[&str] = &[
    "", " ", "  ", "\"", "'", "`", "\\\"", "“", "「", "**", "*", "__", "| ", "[", "(", "const ",
    "let ", "headers[", "- ", "前文 ",
];

const E1_MID_DECORS: &[&str] = &[
    " ",
    "  ",
    "\t",
    "\u{3000}",
    "\u{00A0}",
    "\"",
    "'",
    "`",
    "“",
    "”",
    "‘",
    "’",
    "「",
    "」",
    "『",
    "』",
    "*",
    "**",
    "***",
    " __",
    "__ ",
    "(",
    ")",
    "（",
    "）",
    "(dev)",
    "（测试用）",
    "[",
    "]",
    ": string =",
    ": &str =",
    ": &'static str =",
    ":",
    "：",
    "=",
    "＝",
    ":=",
    "=>",
    ",",
    ";",
    "是",
    "为",
    "就是",
    "是：",
    "为：",
    "\\",
    "\\\"",
    "|",
    " | ",
    "…",
    "·",
    "—",
    "@",
    "#",
    "$",
    "!",
    "-",
    "+",
    "~",
    "%",
    "^",
    "值",
];

/// Characters glued directly onto the secret's tail (they are not slice delimiters or
/// are non-ASCII), which must never dilute the randomness check.
const E1_GLUED_TAILS: &[&str] = &[
    "", "", "@h", "@", "!", ".", "-x", "~", "%", "#a", "$", "…", "·", "—", "，", "”", "\"", ")",
];

const E1_SUFFIXES: &[&str] = &[
    "\n保留后文_ok.",
    "\nnext line benign.",
    "\nend_marker_safe",
    "\n后文测试结束。",
];

fn gen_secret_with_embedded_kw(rng: &mut XorShift64) -> String {
    const EMBED_KWS: &[&str] = &["PwD", "ToKeN", "pWd", "SeCrEt"];
    let kw = EMBED_KWS[rng.next_usize(EMBED_KWS.len())];
    loop {
        let base = gen_random_secret(rng);
        let split = rng.next_usize(base.len() + 1);
        let cand = format!("{}{kw}{}", &base[..split], &base[split..]);
        if cand.len() <= 64 && spec_looks_random(&cand) {
            return cand;
        }
    }
}

fn build_e1_case(rng: &mut XorShift64, idx: usize) -> (String, String, &'static str, usize, usize) {
    let key = E1_KEYS[rng.next_usize(E1_KEYS.len())];
    let pre = E1_PRE_DECORS[rng.next_usize(E1_PRE_DECORS.len())];
    let tail = E1_GLUED_TAILS[rng.next_usize(E1_GLUED_TAILS.len())];
    let suffix = E1_SUFFIXES[rng.next_usize(E1_SUFFIXES.len())];

    let secret = if idx.is_multiple_of(10) {
        gen_secret_with_embedded_kw(rng)
    } else {
        gen_random_secret(rng)
    };

    let body = match idx % 10 {
        // D.1: Keyword glued before & after secret (`token-<sec>-token`, `secret<sec>`).
        1 => format!("{pre}token-{secret}-token{tail}"),
        2 => format!("{pre}secret{secret}{tail}"),
        // D.1: Two or more secret key names on the same line.
        3 => {
            let k2 = E1_KEYS[rng.next_usize(E1_KEYS.len())];
            format!("{pre}{key} | {k2}-{secret}-pwd{tail}")
        }
        4 => format!("{pre}token | secret{secret}{tail}"),
        // Standard decorated key + random secret.
        _ => {
            let mut mid = String::new();
            for _ in 0..rng.next_usize(9) {
                let piece = E1_MID_DECORS[rng.next_usize(E1_MID_DECORS.len())];
                if mid.chars().count() + piece.chars().count() <= 60 {
                    mid.push_str(piece);
                }
            }
            if key.is_ascii() && mid.is_empty() {
                mid.push(' ');
            }
            format!("{pre}{key}{mid}{secret}{tail}")
        }
    };
    let s_start = body.chars().count();
    let input = format!("{body}{suffix}");
    let s_end = input.chars().count();
    (input, secret, suffix, s_start, s_end)
}

fn run_e1_shard(shard_seed: u64, count: usize) {
    let mut rng = XorShift64(shard_seed);

    for i in 0..count {
        let (input, secret, suffix, suffix_orig_char_start, suffix_orig_char_end) =
            build_e1_case(&mut rng, i);

        let r1 = redact(&input).unwrap_or_else(|e| {
            panic!("E1 shard {shard_seed:#x} case {i} failed: {e} on {input:?}")
        });
        assert!(
            !contains_any_8char_sub(&r1.text, &secret),
            "E1 leak on case {i}: secret={secret:?} input={input:?} output={:?}",
            r1.text
        );
        let r2 = redact(&r1.text).unwrap();
        assert_eq!(r2.text, r1.text, "E1 non-idempotent on case {i}: {input:?}");
        assert_eq!(r2.redaction_count(), 0);

        let (ms, me) = r1
            .offset_map
            .map_char_range(suffix_orig_char_start, suffix_orig_char_end);
        let mapped_suffix: String = r1.text.chars().skip(ms).take(me - ms).collect();
        assert_eq!(
            mapped_suffix, suffix,
            "E1 offset_map mismatch on case {i}: input={input:?} output={:?}",
            r1.text
        );

        // D.1 Monotonicity (incl. M1-180 near-budget prefix distances 190..=205):
        // prepending a trigger must NEVER un-redact the secret!
        if i % 4 == 0 {
            let mono_in = if i % 8 == 0 {
                let pad_len = 190 + rng.next_usize(16); // 190..=205
                format!("token{}{input}", " ".repeat(pad_len))
            } else {
                format!("token | {input}")
            };
            let rm = redact(&mono_in).unwrap_or_else(|e| {
                panic!("E1 monotonicity failed on case {i}: {e} on {mono_in:?}")
            });
            assert!(
                !contains_any_8char_sub(&rm.text, &secret),
                "E1 monotonicity violated on case {i}: secret={secret:?} mono_in={mono_in:?} out={:?}",
                rm.text
            );
            assert_eq!(redact(&rm.text).unwrap().text, rm.text);
        }
        // M1-180 paired near-budget monotonicity on `secret-<s1> <s2>`.
        if i % 50 == 0 {
            let s2 = gen_random_secret(&mut rng);
            let pad = " ".repeat(190 + rng.next_usize(11)); // 190..=200
            let base_pair = format!("secret-{secret} {s2}");
            let prefixed_pair = format!("token{pad}{base_pair}");
            let r_base = redact(&base_pair).unwrap();
            let r_pref = redact(&prefixed_pair).unwrap();
            assert!(!contains_any_8char_sub(&r_base.text, &s2));
            assert!(
                !contains_any_8char_sub(&r_pref.text, &s2),
                "M1-180 near-budget monotonicity failed: {prefixed_pair:?} -> {:?}",
                r_pref.text
            );
            assert_eq!(redact(&r_pref.text).unwrap().text, r_pref.text);
        }
    }

    // D.1: 100 consecutive random strings on one line converge cleanly in one call.
    let mut line_100 = String::from("token | ");
    let mut secrets_100 = Vec::with_capacity(100);
    for _ in 0..100 {
        let sec = gen_random_secret(&mut rng);
        line_100.push_str(&sec);
        line_100.push(' ');
        secrets_100.push(sec);
    }
    let r100 = redact(&line_100).expect("100 consecutive random secrets must converge");
    for sec in &secrets_100 {
        assert!(!contains_any_8char_sub(&r100.text, sec));
    }
    assert_eq!(redact(&r100.text).unwrap().text, r100.text);
}

#[test]
fn e1_property_100000_decorated_random_secrets_no_8char_leak_idempotent_and_offset_map() {
    let _ = redact("warmup").unwrap();
    let shards: usize = 8;
    let per_shard: usize = 12_500; // 8 * 12,500 = 100,000 cases
    let t0 = Instant::now();
    std::thread::scope(|s| {
        for idx in 0..shards {
            let seed = 0x5117_BED7_E100_0001_u64
                .wrapping_add((idx as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15));
            s.spawn(move || run_e1_shard(seed, per_shard));
        }
    });
    println!(
        "E1 redaction property test: {} cases passed in {:.2}s",
        shards * per_shard,
        t0.elapsed().as_secs_f64()
    );
}

// ============================================================================
// E3: Independent rule-table & threshold boundary tests (kills text mutations #6, #7, #8)
// ============================================================================

#[test]
fn e3_rule_table_auth_schemes_set_cookie_attrs_excluded_suffixes_and_exact_thresholds() {
    // 1. Every Authorization scheme with a SHORT non-random credential (`ab`, kills mutation #6).
    for scheme in ["Bearer", "Basic", "Token", "ApiKey", "Digest"] {
        let input = format!("Authorization: {scheme} ab");
        let r = redact(&input).unwrap();
        assert_eq!(
            r.text,
            format!("Authorization: {scheme} [REDACTED:auth_header]"),
            "missing auth scheme {scheme}"
        );
    }

    // 2. Every Set-Cookie attribute (kills mutation #7): high-entropy digit-free value
    //    is exempt ONLY in Set-Cookie segment >= 2, and MUST redact in Cookie / Set-Cookie seg 1.
    let val16 = "abcdefghijklmnop"; // 16 distinct letters, entropy 4.0, no digits (safe from L2)
    for attr in [
        "Path", "Domain", "Expires", "Max-Age", "SameSite", "Secure", "HttpOnly",
    ] {
        let sc_attr = format!("Set-Cookie: sid=short; {attr}={val16}");
        assert_eq!(
            redact(&sc_attr).unwrap().text,
            sc_attr,
            "Set-Cookie attribute {attr} was wrongly redacted"
        );
        let req_cookie = format!("Cookie: sid=short; {attr}={val16}");
        assert_eq!(
            redact(&req_cookie).unwrap().text,
            format!("Cookie: sid=short; {attr}=[REDACTED:auth_header]"),
            "Request Cookie {attr} must redact"
        );
    }

    // 3. Every excluded suffix word (kills suffix omissions in BOTH Layer 1 and Layer 2).
    let non_rand_pw = ["correcthorse", "battery"].concat();
    let rand_sec = ["Q7tB", "4eK9wL3s"].concat();
    for suf in [
        "url", "uri", "file", "path", "dir", "count", "limit", "type", "name", "id", "env", "var",
        "expires", "ttl",
    ] {
        let l1_case = format!("password_{suf} = {non_rand_pw}");
        assert_eq!(
            redact(&l1_case).unwrap().text,
            l1_case,
            "Layer 1 failed to exclude suffix {suf}"
        );
        let l2_case = format!("token_{suf} | {rand_sec}");
        assert_eq!(
            redact(&l2_case).unwrap().text,
            l2_case,
            "Layer 2 failed to exclude suffix {suf}"
        );
    }

    // 4. Exact Shannon entropy == 3.0 boundary (kills mutation #8 `>= 3.0` -> `> 3.0` in BOTH L1 & L2):
    //    8 distinct bytes × 2 occurrences each = 16 bytes => H = -8*(1/8)*log2(1/8) = 3.0 EXACT!
    let exact_3_0 = "aabbccddeeffgghh";
    assert_eq!(
        redact(&format!("password={exact_3_0}")).unwrap().text,
        "password=[REDACTED:generic_secret]",
        "exact entropy 3.0 must redact in Layer 1"
    );
    let exact_3_0_l2 = "a1a1b2b2c3c3d4d4"; // 8 distinct bytes × 2 = 16 bytes, H == 3.0 exact, 15 switches
    assert_eq!(
        redact(&format!("token | {exact_3_0_l2}")).unwrap().text,
        "token | [REDACTED:generic_secret]",
        "exact entropy 3.0 must redact in Layer 2"
    );
    let below_3_0 = "aabbccddeeffgghhh"; // entropy ~2.985 < 3.0
    assert_eq!(
        redact(&format!("password={below_3_0}")).unwrap().text,
        format!("password={below_3_0}"),
        "entropy < 3.0 must NOT redact"
    );

    // 5. Exact length 11 vs 12 & distinct bytes 5 vs 6 boundaries.
    let len11 = "aB1cD2eF3gH";
    let len12 = "aB1cD2eF3gH4";
    assert_eq!(len11.len(), 11);
    assert_eq!(len12.len(), 12);
    assert_eq!(
        redact(&format!("password={len11}"))
            .unwrap()
            .redaction_count(),
        0
    );
    assert_eq!(
        redact(&format!("password={len12}"))
            .unwrap()
            .redaction_count(),
        1
    );

    let dist5 = "abcdeabcdeab"; // 12 chars, 5 distinct bytes
    let dist6 = "abcdefabcdef"; // 12 chars, 6 distinct bytes (H = log2(6) = 2.585 < 3.0, check 8 distinct >= 6)
    assert_eq!(
        redact(&format!("password={dist5}"))
            .unwrap()
            .redaction_count(),
        0
    );
    assert_eq!(
        redact(&format!("password={dist6}"))
            .unwrap()
            .redaction_count(),
        0
    );

    // 6. Layer 1 paren note exact 20 vs 21 chars (kills mutation #5).
    let n20 = format!("密码（{}）：{non_rand_pw}", "a".repeat(20));
    let n21 = format!("密码（{}）：{non_rand_pw}", "a".repeat(21));
    assert_eq!(redact(&n20).unwrap().redaction_count(), 1);
    assert_eq!(redact(&n21).unwrap().redaction_count(), 0);
}

// ============================================================================
// E4: Large-input generous-ceiling performance tests (no flaky doubling ratios!)
// ============================================================================

#[test]
fn e4_large_input_adversarial_redaction_finishes_within_generous_ceiling() {
    let _perf_guard = crate::PERF_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _ = redact("warmup").unwrap();
    let ceiling = Duration::from_secs(10);

    // 1. M1-141: 256 KiB unclosed Chinese quote inside function args (was 2.97s release / O(N^2)).
    let m141 = format!("password=f({})", "“,".repeat(65_533));
    let t0 = Instant::now();
    let r = redact(&m141).unwrap();
    assert_eq!(r.text.len(), m141.len());
    assert!(t0.elapsed() < ceiling, "M1-141 took {:?}", t0.elapsed());

    // 2. 1 MiB unclosed `[REDACTED:` placeholder spam (M1-90).
    let ph_1m = format!("password={}", "[REDACTED:".repeat(100_000));
    let t1 = Instant::now();
    let _ = redact(&ph_1m).unwrap();
    assert!(
        t1.elapsed() < ceiling,
        "1 MiB [REDACTED: took {:?}",
        t1.elapsed()
    );

    // 3. Thousands of keys on ONE line (6,000 keys).
    let many_keys = "password=x, token: y; api_key=z; ".repeat(2_000);
    let t2 = Instant::now();
    let _ = redact(&many_keys).unwrap();
    assert!(
        t2.elapsed() < ceiling,
        "6000 keys on 1 line took {:?}",
        t2.elapsed()
    );

    // 4. Thousands of random strings on ONE line (5,000 random strings near keys).
    let rand_chunk = "token | Q7tB4eK9wL3sM2pN | A9xC3vE7gJ1kL5mN | ";
    let many_rands = rand_chunk.repeat(2_500);
    let t3 = Instant::now();
    let res_rands = redact(&many_rands).unwrap();
    assert!(!res_rands.text.contains("Q7tB4eK9wL3sM2pN"));
    assert!(
        t3.elapsed() < ceiling,
        "5000 random strings on 1 line took {:?}",
        t3.elapsed()
    );

    // 5. 1 MiB mixed secrets + prose.
    let sec = ["Z3x7", "Bn9Qa6Lm"].concat();
    let unit = format!("normal line password=\"{sec}\" and https://u:{sec}@h.test/a\n");
    let mix_1m = unit.repeat(16_000);
    let t4 = Instant::now();
    let res_1m = redact(&mix_1m).unwrap();
    assert!(!res_1m.text.contains(&sec));
    assert!(
        t4.elapsed() < ceiling,
        "1 MiB mixed secrets took {:?}",
        t4.elapsed()
    );

    // 6. Round 8 Part A: 1 MiB single slice packed with keywords (`tokentokentoken...` & `token1...`).
    let alpha_tok_1m = "token".repeat(209_715);
    let t5 = Instant::now();
    assert_eq!(redact(&alpha_tok_1m).unwrap().redaction_count(), 0);
    assert!(
        t5.elapsed() < ceiling,
        "1 MiB tokentoken took {:?}",
        t5.elapsed()
    );

    let digit_tok_1m = "token1".repeat(174_762);
    let t6 = Instant::now();
    assert_eq!(redact(&digit_tok_1m).unwrap().redaction_count(), 0);
    assert!(
        t6.elapsed() < ceiling,
        "1 MiB token1 took {:?}",
        t6.elapsed()
    );
}

#[test]
fn r9_adversarial_1mib_url_and_cli_prefix_inputs_remain_linear() {
    let _ = redact("warmup").unwrap();
    let ceiling = Duration::from_secs(10);

    // Round 9 linear perf targets (~1 MiB each): URL `x://h/` + `@`, `token-`, and Chinese key repeats.
    let mut url_1m = "x://h/".repeat(174_762);
    url_1m.push('@');
    let cases: [(&str, String); 7] = [
        ("x://h/...@", url_1m),
        ("token-", "token-".repeat(174_762)),
        ("密码_", "密码_".repeat(149_796)),
        ("密码", "密码".repeat(174_763)),
        ("--密码_", "--密码_".repeat(116_508)),
        ("a密码", "a密码".repeat(149_796)),
        ("数据库密码-", "数据库密码-".repeat(65_536)),
    ];
    for (label, input) in cases {
        let t = Instant::now();
        assert_eq!(redact(&input).unwrap().redaction_count(), 0);
        assert!(
            t.elapsed() < ceiling,
            "1 MiB {label} took {:?}",
            t.elapsed()
        );
    }
}

/// Repeated headers behind never-closed quotes must not rescan to end of line each time.
#[test]
fn r9_repeated_auth_headers_behind_unclosed_quotes_remain_linear() {
    let _ = redact("warmup").unwrap();
    for open in ["“", "‘", "「", "『", "\\\""] {
        for scheme in ["Bearer x", "Basic abc"] {
            let unit = format!("{open}Authorization: {scheme} ");
            let input = unit.repeat((1 << 19) / unit.len());
            let t = Instant::now();
            assert!(redact(&input).unwrap().redaction_count() > 0);
            assert!(
                t.elapsed() < Duration::from_secs(10),
                "512 KiB of {unit:?} took {:?}",
                t.elapsed()
            );
        }
    }
}

// ============================================================================
// Round-8 regressions (M1-160, M1-161, M1-164..M1-166, M1-168..M1-170) & D.2 budget tests
// ============================================================================

#[test]
fn m1_160_m1_161_layer2_internal_keywords_monotonicity_and_single_pass_convergence() {
    let s1 = ["vJk5s0h", "2PwDZ"].concat();
    let s2 = ["vJk5s0h", "2PqDZ"].concat();
    let s3 = ["a1B2c3D4", "e5F6"].concat();
    let s4 = ["AbCdEf", "1ghijk"].concat();

    // M1-160: keyword inside or after secret never suppresses outer trigger.
    for (input, sec) in [
        (format!("token-{s1}"), s1.as_str()),
        (format!("token-{s2}"), s2.as_str()),
        (format!("token-{s3}-token"), s3.as_str()),
        (format!("token-{s3}-count"), s3.as_str()),
        (format!("token_count-{s3}"), s3.as_str()),
    ] {
        let r = redact(&input).unwrap();
        assert!(
            !r.text.contains(sec),
            "M1-160 leak on {input:?} -> {:?}",
            r.text
        );
        assert_eq!(redact(&r.text).unwrap().text, r.text);
    }

    // M1-161: prepending `token | ` never un-redacts `secret<random>`.
    let base = format!("secret{s4}");
    let prefixed = format!("token | secret{s4}");
    assert_eq!(
        redact(&base).unwrap().text,
        "secret[REDACTED:generic_secret]"
    );
    assert_eq!(
        redact(&prefixed).unwrap().text,
        "token | secret[REDACTED:generic_secret]"
    );

    // Contiguous alphanumeric sub-run check: glued `@host.example` dilutes whole-slice
    // tri-class switch density (`7*2 < 25`), so only the alnum run `s4` meets §3.5 randomness.
    let glued_host = format!("token | {s4}@host.example");
    assert_eq!(
        redact(&glued_host).unwrap().text,
        "token | [REDACTED:generic_secret]"
    );

    // Excluded suffix WITHOUT digits stays excluded; placeholder tags never trigger Layer 2.
    assert_eq!(
        redact(&format!("token_count: {s3}")).unwrap().text,
        format!("token_count: {s3}")
    );
    let ph_no_trig = format!("[REDACTED:generic_secret] {s3}");
    assert_eq!(redact(&ph_no_trig).unwrap().text, ph_no_trig);
    let ph_tok_no_trig = format!("[REDACTED:github_token] {s3}");
    assert_eq!(redact(&ph_tok_no_trig).unwrap().text, ph_tok_no_trig);

    // M1-review-7 §4.3: 100 consecutive random strings (1308B) & 369B spaced line converge cleanly!
    let mut line_100 = String::from("token | ");
    for i in 0..100 {
        let _ = write!(line_100, "a1B2c3D4e5{i:02} ");
    }
    let r100 = redact(&line_100).unwrap();
    assert_eq!(r100.redaction_count(), 100);
    assert_eq!(redact(&r100.text).unwrap().text, r100.text);

    let line_14 = format!("token {}{}", " ".repeat(181), format!("{s3} ").repeat(14));
    let r14 = redact(&line_14).unwrap();
    assert_eq!(r14.redaction_count(), 14);
    assert_eq!(redact(&r14.text).unwrap().text, r14.text);
}

#[test]
fn r8_d2_layer2_exact_199_200_201_budget_placeholders_redacted_slices_and_crlf() {
    let sec = ["Q7tB", "4eK9wL3s"].concat();

    // 1. Exact 199th (198 ordinary chars before), 200th (199 before), 201st (200 before) char.
    //    Kills mutation #1 (PROXIMITY_BUDGET 200 -> 199)!
    let at_199 = format!("token{}{sec}", " ".repeat(198));
    let at_200 = format!("token{}{sec}", " ".repeat(199));
    let at_201 = format!("token{}{sec}", " ".repeat(200));
    assert_eq!(
        redact(&at_199).unwrap().redaction_count(),
        1,
        "199th ordinary char must redact"
    );
    assert_eq!(
        redact(&at_200).unwrap().redaction_count(),
        1,
        "200th ordinary char must redact"
    );
    assert_eq!(
        redact(&at_201).unwrap().redaction_count(),
        0,
        "201st ordinary char must NOT redact"
    );

    // 2. Interleaved placeholders of varying lengths consume 0 ordinary chars!
    //    Kills mutation #2 (placeholders consuming 1 budget)!
    let ph_mix =
        "[REDACTED:jwt][REDACTED:auth_header][REDACTED:pem_private_key][REDACTED:generic_secret]";
    let ph_at_199 = format!("token{}{ph_mix}{}{sec}", " ".repeat(100), " ".repeat(98));
    let ph_at_200 = format!("token{}{ph_mix}{}{sec}", " ".repeat(100), " ".repeat(99));
    let ph_at_201 = format!("token{}{ph_mix}{}{sec}", " ".repeat(100), " ".repeat(100));
    assert_eq!(redact(&ph_at_199).unwrap().redaction_count(), 1);
    assert_eq!(redact(&ph_at_200).unwrap().redaction_count(), 1);
    assert_eq!(redact(&ph_at_201).unwrap().redaction_count(), 0);

    // 3. Slices redacted on the same pass ALSO consume 0 ordinary chars!
    let r_slice = ["a1B2c3D4", "e5F6"].concat();
    let red_at_200 = format!(
        "token {r_slice} {r_slice}{}{sec}",
        " ".repeat(197) // 3 spaces + 197 spaces = 199 ordinary chars before `sec`! Wait: 1+1+197 = 199!
    );
    let red_at_201 = format!("token {r_slice} {r_slice}{}{sec}", " ".repeat(198));
    assert_eq!(redact(&red_at_200).unwrap().redaction_count(), 3);
    assert_eq!(redact(&red_at_201).unwrap().redaction_count(), 2);

    // 4. CRLF + blank whitespace-only lines carrying exact 200 budget to next non-empty line.
    let crlf_200 = format!("password:\r\n   \r\n\t\r\n{}{sec}", " ".repeat(199));
    let crlf_201 = format!("password:\r\n   \r\n\t\r\n{}{sec}", " ".repeat(200));
    assert_eq!(redact(&crlf_200).unwrap().redaction_count(), 1);
    assert_eq!(redact(&crlf_201).unwrap().redaction_count(), 0);
}

#[test]
fn m1_166_m1_168_m1_169_auth_curl_url_round8_regressions() {
    // M1-166: Auth scheme credentials include mid-token `]` and `,`, only trimming trailing ones.
    let t_br = ["abcde]", "fghij1"].concat();
    let t_cm = ["abcde,", "fghij1"].concat();
    assert_eq!(
        redact(&format!("Authorization: Bearer {t_br}"))
            .unwrap()
            .text,
        "Authorization: Bearer [REDACTED:auth_header]"
    );
    assert_eq!(
        redact(&format!("Authorization: Bearer {t_cm}"))
            .unwrap()
            .text,
        "Authorization: Bearer [REDACTED:auth_header]"
    );
    assert_eq!(
        redact(&format!("Bearer {t_br}")).unwrap().text,
        "Bearer [REDACTED:auth_header]"
    );
    assert_eq!(
        redact("(Authorization: Bearer tok123),").unwrap().text,
        "(Authorization: Bearer [REDACTED:auth_header]),"
    );

    // M1-168: curl double quotes span newlines and backslash only escapes shell-defined chars.
    let curl_ml = ["curl -u \"u:hello\n", "world\""].concat();
    assert_eq!(
        redact(&curl_ml).unwrap().text,
        "curl -u \"[REDACTED:auth_header]\""
    );
    let curl_bs = ["curl -u \"u:\\x", "\\x\""].concat();
    assert_eq!(
        redact(&curl_bs).unwrap().text,
        "curl -u \"[REDACTED:auth_header]\""
    );
    assert_eq!(
        redact("curl -u \"u:xxxx\"").unwrap().text,
        "curl -u \"u:xxxx\""
    );

    // M1-169: URL scheme length is uncapped (1 char and >16 chars both work).
    let u1 = ["x://u:", "pass@h"].concat();
    let u2 = ["myapplicationtest://u:", "pass@h"].concat();
    assert_eq!(
        redact(&u1).unwrap().text,
        "x://[REDACTED:url_credentials]@h"
    );
    assert_eq!(
        redact(&u2).unwrap().text,
        "myapplicationtest://[REDACTED:url_credentials]@h"
    );
}

#[test]
fn m1_164_m1_165_m1_170_spec_confirmed_behaviors() {
    // M1-164: Non-secret trailing field redacted together; secret next key stops; trailing `,`/`;` excluded.
    let s = ["Q7tB", "4eK9wL3s"].concat();
    assert_eq!(
        redact(&format!("pwd={s};debug=true")).unwrap().text,
        "pwd=[REDACTED:generic_secret]"
    );
    assert_eq!(
        redact(&format!("pwd={s};token=true")).unwrap().text,
        "pwd=[REDACTED:generic_secret];token=true"
    );
    assert_eq!(
        redact("password=abcdefghijk,").unwrap().text,
        "password=abcdefghijk,"
    );
    assert_eq!(
        redact("password=abcdefghijk;").unwrap().text,
        "password=abcdefghijk;"
    );

    // M1-165: CLI `-` prefix starts next option rather than a password value.
    let pw = ["correcthorse", "battery"].concat();
    let cli_flag = format!("--password -{pw}");
    assert_eq!(redact(&cli_flag).unwrap().text, cli_flag);
    assert_eq!(
        redact(&format!("--password {pw}")).unwrap().text,
        "--password [REDACTED:generic_secret]"
    );

    // M1-170: Over-redaction on these non-blocking cases remains clean & idempotent.
    for case in [
        "Cookie: sid=config.auth.secret",
        "Cookie: sid=/var/lib/system/private.txt",
        "https://config.auth.secret@h",
        "password=\"~/Library/Application Support/session.txt\"",
    ] {
        let r1 = redact(case).unwrap();
        assert_eq!(r1.redaction_count(), 1);
        assert_eq!(redact(&r1.text).unwrap().text, r1.text);
    }
}

// ============================================================================
// Round-9 explicit regressions (M1-180..M1-187 + 补 1 + 补 2)
// ============================================================================

#[test]
fn m1_180_m1_181_m1_182_layer2_round9_regressions() {
    let s1 = ["a1B2c3", "D4e5F6"].concat();
    let s2 = ["f9E8d7", "C6b5A4"].concat();
    let pad = " ".repeat(199);

    // M1-180: Redacted whole slice containing internal keyword resets budget to 200.
    let s180 = format!("secret-{s1} {s2}");
    assert_eq!(
        redact(&s180).unwrap().text,
        "secret[REDACTED:generic_secret] [REDACTED:generic_secret]"
    );
    let s180b = format!("token{pad}{s180}");
    let r180b = redact(&s180b).unwrap();
    assert!(!r180b.text.contains(&s1) && !r180b.text.contains(&s2));
    assert_eq!(redact(&r180b.text).unwrap().text, r180b.text);

    // M1-181: Redacted identifier tail still carries 200 into next non-empty line;
    // separated redacted value (`token: <secret>`) does NOT carry.
    let s181 = format!("token-{s1}\r\n\t\r\n{s2}");
    let r181 = redact(&s181).unwrap();
    assert_eq!(
        r181.text,
        "token[REDACTED:generic_secret]\r\n\t\r\n[REDACTED:generic_secret]"
    );
    assert_eq!(redact(&r181.text).unwrap().text, r181.text);
    let s181_sep = format!("token: {s1}\r\n\t\r\n{s2}");
    assert_eq!(
        redact(&s181_sep).unwrap().text,
        format!("token: [REDACTED:generic_secret]\r\n\t\r\n{s2}")
    );

    // M1-182: Chinese keyword extends ASCII identifier (`密码_v2:` carries; `密码_count` excluded).
    let s182 = format!("密码_v2:\r\n\r\n{s2}");
    assert_eq!(
        redact(&s182).unwrap().text,
        "密码_v2:\r\n\r\n[REDACTED:generic_secret]"
    );
    for excl in [
        format!("密码_count | {s2}"),
        format!("密码_count:\r\n\r\n{s2}"),
        format!("密码_url | {s2}"),
        format!("密码Url | {s2}"),
    ] {
        assert_eq!(
            redact(&excl).unwrap().text,
            excl,
            "M1-182 zh excl FP: {excl}"
        );
    }
}

#[test]
fn m1_183_to_m1_187_and_supplements_layer1_round9_regressions() {
    // M1-183: Rejected earlier `://` resumes immediately after `://` so later URL redacts.
    for u in [
        ["x://h/path?next=https://u:", "pass@h"].concat(),
        ["x://h/|https://u:", "pass@h"].concat(),
        ["x://h/,https://u:", "pass@h"].concat(),
        ["https://[::1]/p?u=http://:correct", "horse@h"].concat(),
    ] {
        let out = redact(&u).unwrap().text;
        assert!(
            out.contains("[REDACTED:url_credentials]@h"),
            "M1-183 leak: {u} -> {out}"
        );
    }

    // M1-184 & 补 1: Unmatched `}` followed by alnum stays part of value; dual whitespace/punct split.
    let a184 = ["Authorization: abcde}", "fghij1"].concat();
    assert_eq!(
        redact(&a184).unwrap().text,
        "Authorization: [REDACTED:auth_header]"
    );
    let a_comma = ["Authorization:correct7horse,", "batterystaple text"].concat();
    assert_eq!(
        redact(&a_comma).unwrap().text,
        "Authorization:[REDACTED:auth_header]"
    );
    let a_neg = ["Authorization: Negotiate correct7horse,", "batterystaple"].concat();
    assert_eq!(
        redact(&a_neg).unwrap().text,
        "Authorization: [REDACTED:auth_header]"
    );

    // M1-185: Enclosing quote (including backslash-escaped quotes like `\"...\"`) closing
    // `"Authorization: Bearer r"` is NOT a Python string prefix `r"`.
    for sch in ["Bearer", "Basic", "Token", "ApiKey"] {
        for w in ["r", "b", "f", "u", "br", "rb"] {
            for (qa, qb) in [
                ("\"", "\""),
                ("\\\"", "\\\""),
                ("'", "'"),
                ("\\'", "\\'"),
                ("`", "`"),
                ("\\`", "\\`"),
                ("\\\\\\\"", "\\\\\\\""),
            ] {
                let hdr = format!("{qa}Authorization: {sch} {w}{qb}");
                assert_eq!(
                    redact(&hdr).unwrap().text,
                    format!("{qa}Authorization: {sch} [REDACTED:auth_header]{qb}"),
                    "M1-185 leak on {hdr}"
                );
            }
            let json_hdr = format!("{{\"Authorization\": \"{sch} {w}\"}}");
            assert_eq!(
                redact(&json_hdr).unwrap().text,
                format!("{{\"Authorization\": \"{sch} [REDACTED:auth_header]\"}}"),
                "M1-185 json leak on {json_hdr}"
            );
        }
    }
    assert_eq!(
        redact("\\\"Authorization: Bearer \\\\\\\"tok9\\\\\\\"\\\"")
            .unwrap()
            .text,
        "\\\"Authorization: Bearer \\\\\\\"[REDACTED:auth_header]\\\\\\\"\\\""
    );
    let ck = ["\\\"Cookie: a=correct7horse_", "batterystaple\\\""].concat();
    assert_eq!(
        redact(&ck).unwrap().text,
        "\\\"Cookie: a=[REDACTED:auth_header]\\\""
    );
}

#[test]
fn m1_186_m1_187_and_zh_cli_layer1_round9_regressions() {
    // M1-186: `curl -#u` and `curl -:u` boolean short flag clusters (while `-bu` is NOT).
    assert_eq!(
        redact(&["curl -#u u:", "pass"].concat()).unwrap().text,
        "curl -#u [REDACTED:auth_header]"
    );
    assert_eq!(
        redact(&["curl -:u u:", "pass"].concat()).unwrap().text,
        "curl -:u [REDACTED:auth_header]"
    );
    let bu = ["curl -bu u:", "pass"].concat();
    assert_eq!(redact(&bu).unwrap().text, bu);

    // M1-187: Narrow IPv6 check — `[sam]:pass@h` & `[:pass@h` redact, `[::1]:8080/@org` stays.
    assert_eq!(
        redact(&["x://[sam]:", "pass@h"].concat()).unwrap().text,
        "x://[REDACTED:url_credentials]@h"
    );
    assert_eq!(
        redact(&["http://[:", "pass@h"].concat()).unwrap().text,
        "http://[REDACTED:url_credentials]@h"
    );
    assert_eq!(
        redact("https://[::1]:8080/@org/pkg").unwrap().text,
        "https://[::1]:8080/@org/pkg"
    );
    assert_eq!(
        redact("https://[fe80::1%25eth0]:8080/@org").unwrap().text,
        "https://[fe80::1%25eth0]:8080/@org"
    );

    // 补 2: Chinese CLI flags with leading identifier (`--API密钥`, `--数据库密码`), bounded at 40 chars.
    let v_api = ["correct7horse", "batterystaple"].concat();
    let v_pw = ["correcthorse", "batterystaple"].concat();
    assert_eq!(
        redact(&format!("cmd --API密钥 {v_api} --x")).unwrap().text,
        "cmd --API密钥 [REDACTED:generic_secret] --x"
    );
    assert_eq!(
        redact(&format!("cmd --数据库密码 {v_pw} --x"))
            .unwrap()
            .text,
        "cmd --数据库密码 [REDACTED:generic_secret] --x"
    );
    let over_40 = format!("cmd --{}密码 {v_pw}", "a".repeat(39));
    assert_eq!(redact(&over_40).unwrap().text, over_40);
}
