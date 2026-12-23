//! Regressions M1-190..M1-195 plus stricter whole-output assertions for auth headers (§3.5).

use std::time::{Duration, Instant};

use crate::redact::primitives::ByteMatch;
use crate::redact::spans::{apply_byte_matches, map_byte_matches};
use crate::redact::{RedactKind, redact};

fn text(input: &str) -> String {
    let out = redact(input).unwrap().text;
    assert_eq!(redact(&out).unwrap().text, out, "not idempotent: {input:?}");
    out
}

/// Whole-output equality: no byte of the credential may survive on either side, and the
/// closing quote with its escapes must stay (M1-185, M1-191).
#[test]
fn enclosed_scheme_credentials_are_replaced_exactly_at_every_escape_depth() {
    let quotes = [
        ('"', '"'),
        ('\'', '\''),
        ('`', '`'),
        ('“', '”'),
        ('‘', '’'),
        ('「', '」'),
        ('『', '』'),
    ];
    let creds = ["r", "b", "f", "u", "br", "rb", "z", "x7", "qwerty"];
    for (open, close) in quotes {
        for scheme in ["Bearer", "Basic", "Token", "ApiKey"] {
            for cred in creds {
                for open_bs in 0..4 {
                    for close_bs in 0..=open_bs {
                        let head =
                            format!("{}{open}Authorization: {scheme} ", "\\".repeat(open_bs));
                        let tail = format!("{}{close}", "\\".repeat(close_bs));
                        assert_eq!(
                            text(&format!("{head}{cred}{tail}")),
                            format!("{head}[REDACTED:auth_header]{tail}"),
                            "cred={cred} open_bs={open_bs} close_bs={close_bs}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn one_letter_credential_before_an_unrelated_quote_is_not_a_python_prefix() {
    // M1-192: an ASCII quote across whitespace is ambiguous, so more may go but never less.
    for cred in ["r", "b", "f", "u", "br", "z"] {
        for tail in ["", " tail", " x"] {
            let out = text(&format!("\" Authorization: Basic {cred}\"{tail}"));
            assert!(
                out.starts_with("\" Authorization: Basic [REDACTED:auth_header]"),
                "{out}"
            );
        }
    }
    // A real Python literal is still covered, and interpolation is still kept.
    assert!(!text("Authorization: Bearer r\"abc\"").contains("abc"));
    let interpolated = "Authorization: Bearer f\"{token}\"";
    assert_eq!(text(interpolated), interpolated);
}

/// M1-200 / M1-211: whitespace between the enclosing quote and the header name leaks nothing.
/// Chinese quotes have a direction, so there the output is exact as well.
#[test]
fn enclosing_quote_across_inline_whitespace_leaks_nothing() {
    let unschemed = ["abcdef", "ghijkl"].concat();
    for lead in [
        "",
        "x = ",
        "curl -H ",
        "(",
        "日志：",
        "日志",
        "k: ",
        "done ",
    ] {
        for ws in ["", " ", "  ", "\t", "\u{3000}"] {
            for (open, close, exact) in [
                ("\"", "\"", false),
                ("'", "'", false),
                ("`", "`", false),
                ("\\\"", "\\\"", false),
                ("“", "”", true),
                ("‘", "’", true),
                ("「", "」", true),
                ("『", "』", true),
            ] {
                for tail in ["", " x", " *", " note", " 结束", ", next"] {
                    for (kept, cred) in [("Basic ", "r"), ("", unschemed.as_str())] {
                        let head = format!("{lead}{open}{ws}Authorization: {kept}");
                        let out = text(&format!("{head}{cred}{close}{tail}"));
                        assert!(
                            out.starts_with(&format!("{head}[REDACTED:auth_header]")),
                            "{out}"
                        );
                        if exact || ws.is_empty() {
                            assert_eq!(out, format!("{head}[REDACTED:auth_header]{close}{tail}"));
                        }
                    }
                }
            }
        }
    }
}

/// M1-210: a string that merely ends before the header does not enclose it.
#[test]
fn string_closed_before_the_header_does_not_cut_it_short() {
    let strong = ["abcdefgh", "ijk7"].concat();
    for before in [
        "\"tag=\"",
        "\"done \"",
        "\"done!\"",
        "'a: '",
        "`x `",
        "“tag=”",
        "\\\"a,\\\"",
    ] {
        for header in [
            "Authorization: Basic \"kiwi5\"".to_owned(),
            "Authorization: Digest username=\"plum42\", response=\"kiwi5\"".to_owned(),
            format!("Authorization: Hawk id=\"dh37\", mac=\"{strong}\""),
            format!("Authorization: \"{strong}\""),
            format!("Cookie: sid=\"{strong}\""),
            format!("Cookie: a=1; sid=\"{strong}\""),
            format!("Set-Cookie: sid=\"{strong}\"; Path=/"),
        ] {
            let out = text(&format!("{before} {header}"));
            for cred in ["kiwi5", "plum42", strong.as_str()] {
                assert!(!out.contains(cred), "{before} {header} -> {out}");
            }
        }
    }
}

/// M1-201: an unclosed literal is covered to the end of the line, prefix letters included.
#[test]
fn unclosed_python_literal_credentials_are_covered_to_end_of_line() {
    for prefix in ["", "r", "b", "f", "u", "br", "Rb"] {
        for quote in ["\"", "'", "\\\""] {
            for scheme in ["Bearer", "Basic", "Token", "ApiKey"] {
                let out = text(&format!(
                    "Authorization: {scheme} {prefix}{quote}plum42 kiwi\nnext"
                ));
                assert!(!out.contains("plum") && !out.contains("kiwi"), "{out}");
                assert!(out.ends_with("\nnext"), "{out}");
            }
        }
    }
}

/// M1-193 / M1-194: each way of cutting segments must be able to match on its own.
#[test]
fn unschemed_auth_segments_match_under_either_cut() {
    let strong = ["abcde1", "fghijk"].concat();
    let filler = "a".repeat(16);
    for scheme in ["", "Negotiate ", "AWS4-HMAC-SHA256 "] {
        for sep in [
            ",", ";", "\"", "'", "`", "“", "”", "‘", "’", "「", "」", "『", "』",
        ] {
            for body in [
                format!("{strong}{sep}{filler}"),
                format!("{filler}{sep}{strong}"),
                format!("{strong}{sep}{filler} text"),
            ] {
                let out = text(&format!("Authorization: {scheme}{body}"));
                assert!(!out.contains(&strong), "{scheme:?} {sep:?} -> {out}");
            }
        }
        // Whitespace cut only: neither half qualifies once split at the comma.
        let joined = ["correct7horse,", "batterystaple"].concat();
        let out = text(&format!("Authorization: {scheme}{joined} text"));
        assert!(!out.contains("correct7horse"), "{scheme:?} -> {out}");
    }
    // Quoted parameters do not end an unenclosed header.
    let mac = ["6R4rV5iE", "NPoymWwjeHzj"].concat();
    let out = text(&format!("Authorization: Hawk id=\"dh37\", mac=\"{mac}\""));
    assert!(!out.contains(&mac), "{out}");
}

#[test]
fn chinese_cli_flag_prefix_limit_counts_the_leading_dashes() {
    let value = ["correct7horse", "batterystaple"].concat();
    for (prefix_len, redacted) in [(0, true), (1, true), (38, true), (39, false)] {
        let out = text(&format!("cmd --{}密码 {value}", "a".repeat(prefix_len)));
        assert_eq!(!out.contains(&value), redacted, "prefix {prefix_len}");
    }
}

/// M1-190 / M1-195 and neighbours: one opener followed by a long run it never closes.
#[test]
fn unclosed_brackets_and_backslash_runs_remain_linear() {
    let _perf_guard = crate::PERF_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _ = redact("warmup").unwrap();
    // M1-202: each quote is escaped one level deeper, so none closes an earlier one.
    for head in [
        "Authorization: Basic r",
        "Authorization: Basic ",
        "\"Authorization: Basic r",
        "Authorization: x r",
        "Cookie: a=",
        "password=r",
    ] {
        let mut input = String::new();
        for depth in 1..=1448 {
            input.push_str(head);
            input.push_str(&"\\".repeat(depth));
            input.push_str("\" ");
        }
        let t = Instant::now();
        let _ = redact(&input).unwrap();
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "{head:?} {:?}",
            t.elapsed()
        );
    }
    let size = 1 << 19;
    let cases = [
        ("", "x://[h/", "@h"),
        ("", "x://[::1", "@h"),
        ("", "x://[::1%", "@h"),
        ("password=f(", "\\", ""),
        ("password=f(", "\\", ")"),
        ("password=f(", "r\\", ")"),
        ("password=\"", "\\", ""),
        ("Authorization: Bearer ", "\\", "\""),
        ("\\\"Authorization: Bearer ", "\\", "\""),
        ("curl -u ", "\\", ""),
        ("Cookie: a=\"", "\\", ""),
    ];
    for (head, unit, tail) in cases {
        let input = format!("{head}{}{tail}", unit.repeat(size / unit.len()));
        let t = Instant::now();
        let _ = redact(&input).unwrap();
        assert!(
            t.elapsed() < Duration::from_secs(10),
            "{head:?} + {unit:?}.. + {tail:?} took {:?}",
            t.elapsed()
        );
    }
}

/// Padding on both sides of a quoted header must not hide a lone credential.
#[test]
fn padded_enclosing_quotes_do_not_hide_a_lone_credential() {
    let cred = ["abcdef", "ghijkl"].concat();
    for (open, close) in [("\"", "\""), ("'", "'"), ("\\\"", "\\\""), ("“", "”")] {
        for ws in [" ", "  ", "\t", "\u{3000}"] {
            for tail in ["", " x"] {
                let out = text(&format!("{open}{ws}Authorization: {cred}{ws}{close}{tail}"));
                assert!(!out.contains(&cred), "{out}");
            }
        }
    }
}

/// `"{name}"` is an interpolation, not a credential, whether or not its string is closed.
#[test]
fn quoted_brace_interpolation_after_a_scheme_stays_readable() {
    for input in [
        "Authorization: Basic \"{plum42}\"",
        "Authorization: Basic \"{plum42}",
    ] {
        assert_eq!(text(input), input);
    }
}

/// M1-220: padding before the closing quote must not dilute a cookie value below the threshold.
#[test]
fn padding_inside_enclosing_quotes_does_not_hide_a_cookie() {
    let cred = ["abcdef", "ghijkl"].concat();
    for key in ["Cookie", "Set-Cookie"] {
        for (open, close) in [("\"", "\""), ("'", "'"), ("`", "`"), ("\\\"", "\\\"")] {
            for lead in ["", "done", "curl -H "] {
                for pad in [0, 1, 16, 64] {
                    let pad = " ".repeat(pad);
                    let out = text(&format!("{lead}{open} {key}: sid={cred}{pad}{close} -v"));
                    assert!(!out.contains(&cred), "{out}");
                }
            }
        }
    }
}

/// M1-221: a header read to the end of the line must not swallow the headers after it.
#[test]
fn later_headers_on_the_same_line_are_still_read() {
    let lone = ["abcdef", "ghijkl"].concat();
    let strong = ["abcdefgh", "ijk7"].concat();
    let firsts = [
        "Authorization: ".to_owned(),
        "Authorization: x".to_owned(),
        "Authorization: \"x".to_owned(),
        "Authorization: “x".to_owned(),
        "\" Authorization: x\"".to_owned(),
        "'Authorization: x'".to_owned(),
        format!("\" Authorization: {lone}\""),
        format!("\"Authorization: {lone}\""),
        "Proxy-Authorization, Origin".to_owned(),
    ];
    let seconds = [
        ("Proxy-Authorization: Basic kiwi5".to_owned(), "kiwi5"),
        ("Authorization: Bearer plum".to_owned(), "plum"),
        (format!("Authorization: {lone}"), lone.as_str()),
        (format!("authorization: Negotiate {strong}"), &strong),
    ];
    for first in &firsts {
        for (second, cred) in &seconds {
            for (glue, close) in [
                (" -H \"", "\""),
                (" -H '", "' -v"),
                (" -H \" ", " \""),
                (", ", ""),
                (" ", ""),
                (" 然后「", "」"),
                (";", ""),
            ] {
                let out = text(&format!("{first}{glue}{second}{close}"));
                assert!(!out.contains(cred), "{first}{glue}{second}{close} -> {out}");
            }
        }
    }
    for first in [
        "Cookie: a=b",
        "\" Cookie: a=b\"",
        "Cookie: \"a=b",
        "Cookie: x",
    ] {
        for glue in [" -H \"", " -H \" ", ", "] {
            for value in [
                format!("sid={lone}"),
                format!("a=1; sid={lone}"),
                format!("cookie={lone}"),
                format!("cookie=>{lone}"),
            ] {
                let out = text(&format!("{first}{glue}Cookie: {value}\""));
                assert!(
                    !out.contains(&lone),
                    "{first}{glue}Cookie: {value} -> {out}"
                );
            }
        }
    }
}

/// M1-230: a credential that runs into the next header must not hide that header's value.
/// M1-231: the next header may follow a log label or any other punctuation.
#[test]
fn headers_glued_to_a_credential_or_a_label_are_still_read() {
    let lone = ["abcdef", "ghijkl"].concat();
    for scheme in ["Basic", "Bearer", "Token", "ApiKey", "Digest", "Negotiate"] {
        for first in ["kiwi5", "x", ""] {
            for glue in [
                ";", ",", "|", "&", ".", "/", ":", "=", "; ", " 响应:", " header=", " -", "\n",
            ] {
                for (second, cred) in [
                    ("Proxy-Authorization: Basic plum42", "plum42"),
                    ("Authorization: Bearer plum42", "plum42"),
                    (&*format!("Authorization: {lone}"), &*lone),
                ] {
                    let input = format!("Authorization: {scheme} {first}{glue}{second}");
                    let out = text(&input);
                    assert!(!out.contains(cred), "{input} -> {out}");
                }
            }
        }
    }
    for label in ["响应:", "header=", "resp.", "a/", "req-"] {
        for (first, second) in [
            ("Authorization: x", "Authorization: Basic plum42"),
            ("Cookie: a=b", "Cookie: sid=plum42plum42"),
        ] {
            let input = format!("{label}{first} {label}{second}");
            if label == "req-" && second.starts_with("Cookie") {
                continue; // `req-cookie` is another name, not a cookie header.
            }
            let out = text(&input);
            assert!(!out.contains("plum42"), "{input} -> {out}");
        }
    }
}

/// M1-240, M1-241: a value that contains the name of another header is still judged as a whole,
/// also after earlier headers on the line.
#[test]
fn values_that_look_like_headers_are_still_judged_as_a_whole() {
    let names = [
        "Authorization",
        "Proxy-Authorization",
        "Cookie",
        "Set-Cookie",
    ];
    let values = ["=kiwi5", ":abcde", "=", "=abcdefghijkl", "/kiwi5", "-kiwi5"];
    let mut checked = 0;
    for key in [
        "Authorization:",
        "Authorization: ",
        "Cookie:b=",
        "Set-Cookie: b=",
    ] {
        for name in names {
            for value in values {
                for lead in ["", "a/", "x="] {
                    let header = format!("{key}{lead}{name}{value}");
                    if text(&header) == header {
                        continue; // Not a credential on its own either.
                    }
                    checked += 1;
                    for first in [
                        "Authorization: x ",
                        "Cookie:a=oooooooo ",
                        "Set-Cookie:a=b; Path=/ ",
                        "Authorization: Basic x;",
                    ] {
                        let out = text(&format!("{first}{header}"));
                        assert!(!out.ends_with(&header[key.len()..]), "{first}{header}");
                    }
                }
            }
        }
    }
    assert!(checked > 150, "{checked}");
    for glue in [";", "=", "/", " \"x "] {
        let out = text(&format!("Bearer x{glue}Bearer abcdefghijk7"));
        assert!(!out.contains("abcdefghijk7"), "{out}");
    }
    assert_eq!(
        text("Authorization:Authorization=kiwi5"),
        "Authorization:[REDACTED:auth_header]"
    );
}

/// M1-250, M1-251: every credential on a line is redacted, whichever headers surround it and
/// whichever header names the credentials contain.
#[test]
fn every_credential_on_a_line_is_redacted() {
    // `#` stands for a number that is unique on the line and part of the credential.
    let templates = [
        ("Authorization: Basic plum#", "plum#"),
        ("Authorization: Bearer x/Cookie:plum#", "x/Cookie:plum#"),
        ("Authorization:Authorization=plum#", "Authorization=plum#"),
        (
            "Authorization: a/Authorization=plum#",
            "a/Authorization=plum#",
        ),
        (
            "Proxy-Authorization: Digest username=a, response=plum#",
            "plum#",
        ),
        ("Authorization: Negotiate abcdefplum#", "abcdefplum#"),
        ("Cookie:cookie=abcdefplum#", "abcdefplum#"),
        ("Cookie: a=b; cookie=abcdefplum#", "abcdefplum#"),
        ("Cookie:a=Cookie:plum#", "Cookie:plum#"),
        ("Set-Cookie: sid=abcdefplum#; Path=/", "abcdefplum#"),
        ("Bearer abcdefplum#", "abcdefplum#"),
        ("Bearer \"abcdefplum#\"", "abcdefplum#"),
    ];
    let numbered = |(header, secret): (&str, &str), n: &str| {
        let (header, secret) = (header.replace('#', n), secret.replace('#', n));
        assert!(!text(&header).contains(&secret), "{header}");
        (header, secret)
    };
    for first in templates {
        for second in templates {
            for third in templates {
                let [a, b, c] =
                    [(first, "41"), (second, "52"), (third, "63")].map(|(t, n)| numbered(t, n));
                for glue in [" ", "; "] {
                    let input = [&*a.0, &*b.0, &*c.0].join(glue);
                    let out = text(&input);
                    for (_, secret) in [&a, &b, &c] {
                        assert!(!out.contains(secret), "{input} -> {out}");
                    }
                }
            }
        }
    }
    for (input, expected) in [
        (
            "Cookie:cookie=aobcdeookiCC Cookie:o=ooooo",
            "Cookie:cookie=[REDACTED:auth_header] Cookie:o=ooooo",
        ),
        (
            "Cookie:a=Cookie:abcde Cookie:o=oooooo",
            "Cookie:a=[REDACTED:auth_header] Cookie:o=oooooo",
        ),
        (
            "Authorization:Authorization= Authorization:Basic x",
            "Authorization:[REDACTED:auth_header] Authorization:Basic [REDACTED:auth_header]",
        ),
    ] {
        assert_eq!(text(input), expected);
    }
    // The true end may be several header names away.
    let next = format!(" Cookie:o={}", "o".repeat(60));
    for nested in 1..=6 {
        let value = format!("{}abcdefg", "Cookie:".repeat(nested));
        assert_eq!(
            text(&format!("Cookie:a={value}{next}")),
            format!("Cookie:a=[REDACTED:auth_header]{next}")
        );
    }
}

/// Matches of the original text that end in the same placeholder become one replacement.
#[test]
fn mapped_matches_sharing_a_placeholder_are_merged() {
    let span = |start, end| ByteMatch {
        start,
        end,
        kind: RedactKind::GenericSecret,
    };
    let original = "密a1b2c3d4e5f6尾";
    let first = apply_byte_matches(original, &[span(5, 13)]);
    assert_eq!(first.text, "密a1[REDACTED:generic_secret]f6尾");
    let mapped = map_byte_matches(
        original,
        &first.text,
        &first.offset_map,
        &[span(3, 8), span(8, 15)],
    );
    assert_eq!(mapped, [span(3, first.text.len() - "尾".len())]);
}

/// Past a fixed number of headers on one line, the rest of the line is redacted unread.
#[test]
fn many_headers_on_one_line_never_leak() {
    let creds: Vec<String> = (10..99).map(|n| format!("plum{n}")).collect();
    for name in [
        "Authorization: Basic ",
        "Cookie: sid=abcdefgh",
        "Bearer \"abcdefgh",
    ] {
        let line = creds.join(&format!(" {name}"));
        let line = format!("{name}{line}");
        let out = text(&format!("{line}\nnext {line}\nend"));
        assert!(!out.contains("plum"), "{out}");
        assert!(out.contains("\nnext ") && out.ends_with("\nend"), "{out}");
        assert_eq!(text(&out), out);
    }
    // The limit counts per line, and a line within it keeps its ordinary text.
    let within = "Cookie: a=b; ".repeat(8) + "tail";
    let lines = [&*within; 5].join("\n");
    assert_eq!(text(&lines), lines);
    assert!(!text(&format!("Cookie: a=b; {within}")).contains("tail"));
}

/// M1-252: a keyword still points at what follows it after an earlier value took it along.
#[test]
fn keywords_inside_a_redacted_value_still_cover_what_follows() {
    let random = ["Q7tB4e", "K9wL3s"].concat();
    let mut heads: Vec<String> = (7..=10)
        .flat_map(|n| {
            [
                "Cookie:",
                "Cookie:a=1; ",
                "Authorization: x ",
                "Bearer \"x\" ",
            ]
            .map(|unit| unit.repeat(n))
        })
        .collect();
    heads.push("Authorization:Authorization=7 ".into());
    heads.push("Authorization: Digest a=1, ".into());
    for head in heads {
        for keyword in ["pwd", "token", "密钥", "x-api-key"] {
            for newline in ["\n", "\r\n", "\n\n", "\r\n \r\n"] {
                let input = format!("前{head}{keyword}{newline}{random} 后");
                let result = redact(&input).unwrap();
                let out = &result.text;
                assert!(!out.contains(&random), "{input} -> {out}");
                let tail = format!("{newline}[REDACTED:generic_secret] 后");
                assert!(out.ends_with(&tail), "{input} -> {out}");
                assert_eq!(&text(out), out);
                // The last character keeps its place in the offset map.
                let (chars, out_chars) = (input.chars().count(), out.chars().count());
                assert_eq!(
                    result.offset_map.map_char_range(chars - 1, chars),
                    (out_chars - 1, out_chars)
                );
            }
        }
    }
}

/// M1-222: however headers, quotes and braces repeat, each position is read a bounded number of
/// times.
#[test]
fn repeated_headers_on_one_line_remain_linear() {
    let _perf_guard = crate::PERF_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for unit in [
        "Authorization:},",
        ".Authorization:}, ",
        "Authorization:x} ",
        "\" Authorization: x\" ",
        "\" Authorization: x ",
        "' Authorization: x\" ",
        "Authorization: \"x ",
        "Authorization:“x ",
        "“Authorization: x ",
        ".Authorization:'x",
        "Authorization: Authorization: ",
        "\" Cookie: a=b\" ",
        "\" Cookie: a ",
        "Cookie: \"a=b; ",
        "Cookie:cookie=",
        "}`cookie=",
        "; r'cookie=",
        "\\\"cookie=;cookie=}",
        "x\"cookie=",
        ".Cookie:a ",
        ";Authorization:x",
        "Bearer \"x ",
        "Bearer x;",
        "Bearer 'x \"Bearer ",
        ";Authorization: Basic x",
        ";Authorization:Basic",
        "=Authorization: x ",
        "=Authorization: Basic Authorization: Basic ",
        ":Cookie:a",
    ] {
        for tail in [String::new(), " ".repeat(64 * 1024) + "Authorization: x"] {
            let input = unit.repeat(512 * 1024 / unit.len()) + &tail;
            let t = Instant::now();
            let _ = redact(&input);
            assert!(
                t.elapsed() < Duration::from_secs(10),
                "{unit:?} took {:?}",
                t.elapsed()
            );
        }
    }
}
