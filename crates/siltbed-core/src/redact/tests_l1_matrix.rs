//! Systematic single-form Layer 1 redaction matrix (KV, Auth, Curl, URL) with an
//! explicit, spec-justified exception table. Designed to run in well under 10s in debug
//! while preserving full coverage of syntax × embedded punctuation × outer wrapping.

use std::time::Instant;

use super::redact;

/// Any 5-byte fragment of either alphanumeric half surviving in the output counts as a leak.
fn has_5byte_alnum_leak(out: &str, val: &str) -> bool {
    val.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|p| p.len() >= 5)
        .any(|p| (0..=p.len() - 5).any(|i| out.contains(&p[i..i + 5])))
}

const PUNCT: &str = "!#$%&()*+,-./:;=?@[\\]^_{|}~<>";

const WRAPS: &[(&str, &str)] = &[
    ("", ""),
    ("text ", " text"),
    ("\"", "\""),
    ("'", "'"),
    ("`", "`"),
    ("“", "”"),
    ("(", ")"),
    ("[", "]"),
    ("{", "}"),
    ("（", "）"),
    ("x://h/p?q=1 ", ""),
    ("https://h/p?next=1&", ""),
    ("| ", " |"),
    ("中文", "。"),
    ("", ", next=1"),
    ("", ";"),
    ("\\\"", "\\\""),
    ("", "\r\nnext"),
    ("a@b ", ""),
];

fn assert_matrix_case(label: &str, input: &str, secret_val: &str, allowed_exception: bool) {
    let res = redact(input).unwrap_or_else(|e| panic!("matrix ERR [{label}]: {e} on {input:?}"));
    let leaked = has_5byte_alnum_leak(&res.text, secret_val);
    if allowed_exception {
        // Explicit spec-allowed exception: still verify idempotency and no error.
        assert_eq!(
            redact(&res.text).unwrap().text,
            res.text,
            "matrix exception non-idempotent [{label}]: {input:?}"
        );
    } else {
        assert!(
            !leaked,
            "matrix LEAK [{label}]: input={input:?} -> out={:?}",
            res.text
        );
    }
}

const KV_KEYS: &[(&str, bool)] = &[
    ("password", true),
    ("passwd", true),
    ("pwd", true),
    ("密码", true),
    ("口令", true),
    ("数据库密码", true),
    ("DB_PASSWORD", true),
    ("api_key", false),
    ("API key", false),
    ("X-Api-Key", false),
    ("access-key", false),
    ("private key", false),
    ("secret", false),
    ("client_secret", false),
    ("token", false),
    ("access_token", false),
    ("credential", false),
    ("密钥", false),
    ("私钥", false),
    ("令牌", false),
    ("API密钥", false),
];

#[test]
fn r9_l1_single_form_matrix_kv_and_cli() {
    let t0 = Instant::now();
    let seps = [
        ":", ": ", "：", "=", " = ", "＝", ":=", " => ", "是", "为", "就是",
    ];
    let quotes = [
        ("\"", "\""),
        ("'", "'"),
        ("`", "`"),
        ("“", "”"),
        ("‘", "’"),
        ("「", "」"),
        ("『", "』"),
        ("\\\"", "\\\""),
        ("b\"", "\""),
        ("f'", "'"),
    ];
    let puncts: Vec<String> = PUNCT
        .chars()
        .map(|c| c.to_string())
        .chain([String::new()])
        .collect();
    let (mut total, mut exc_dotted, mut exc_fn_call) = (0usize, 0usize, 0usize);

    for (ki, &(key, is_pw)) in KV_KEYS.iter().enumerate() {
        let (h1, h2) = if is_pw {
            ("correcthorse", "batterystaple")
        } else {
            ("correct7horse", "batterystaple")
        };
        let sep_slice: &[&str] = if ki < 6 || key == "API密钥" || key == "api_key" {
            &seps
        } else {
            &[": ", "=", "：", "是"]
        };
        for &sep in sep_slice {
            for c in &puncts {
                let val = format!("{h1}{c}{h2}");
                // Spec §3.5 exception 1: digit-free dotted identifier path (`correcthorse.batterystaple`).
                let is_dotted_exc = is_pw && c == ".";
                for &(a, b) in WRAPS {
                    // Spec §3.5 exception 2: complete function call (`fn(arg)`) whose argument
                    // `batterystaple` contains no digit (applies to all keys regardless of
                    // whether the function name itself contains a digit).
                    let is_fn_exc = c == "(" && b == ")";
                    exc_dotted += usize::from(is_dotted_exc);
                    exc_fn_call += usize::from(is_fn_exc);
                    assert_matrix_case(
                        &format!("kv key={key} sep={sep} c={c} wrap={a}{b}"),
                        &format!("{a}{key}{sep}{val}{b}"),
                        &val,
                        is_dotted_exc || is_fn_exc,
                    );
                    total += 1;
                }
                for &(qa, qb) in &quotes {
                    exc_dotted += usize::from(is_dotted_exc);
                    assert_matrix_case(
                        &format!("kvq key={key} sep={sep} c={c} q={qa}{qb}"),
                        &format!("{key}{sep}{qa}{val}{qb} tail"),
                        &val,
                        is_dotted_exc,
                    );
                    total += 1;
                }
            }
        }
        let flag = key.replace([' ', '_'], "-");
        for c in &puncts {
            let val = format!("{h1}{c}{h2}");
            let is_dotted_exc = is_pw && c == ".";
            for (tag, input) in [
                ("cli", format!("cmd --{flag} {val} --x")),
                ("cli=", format!("cmd --{flag}={val} --x")),
            ] {
                assert_matrix_case(
                    &format!("{tag} flag={flag} c={c}"),
                    &input,
                    &val,
                    is_dotted_exc,
                );
                total += 1;
            }
        }
    }
    assert!(exc_dotted > 0 && exc_fn_call > 0);
    println!(
        "L1 matrix KV: {total} cases passed in {:.2}s",
        t0.elapsed().as_secs_f64()
    );
}

const AUTH_SCHEMES: &[&str] = &[
    "",
    "Bearer ",
    "Basic ",
    "Token ",
    "ApiKey ",
    "Digest ",
    "Negotiate ",
    "AWS4-HMAC-SHA256 ",
];

#[test]
fn r9_l1_single_form_matrix_auth_and_cookie() {
    let t0 = Instant::now();
    let puncts: Vec<String> = PUNCT
        .chars()
        .filter(|c| !"<>".contains(*c))
        .map(|c| c.to_string())
        .chain([String::new()])
        .collect();
    let mut total = 0usize;

    for key in ["Authorization", "Proxy-Authorization"] {
        let seps: &[&str] = if key == "Authorization" {
            &[":", ": ", "：", "=", "=>", ", "]
        } else {
            &[": ", "="]
        };
        let wraps: &[(&str, &str)] = if key == "Authorization" {
            WRAPS
        } else {
            &[("", ""), ("\"", "\""), ("\\\"", "\\\""), ("{", "}")]
        };
        for &sep in seps {
            for &sch in AUTH_SCHEMES {
                for c in &puncts {
                    let val = format!("correct7horse{c}batterystaple");
                    for &(a, b) in wraps {
                        let input = format!("{a}{key}{sep}{sch}{val}{b}");
                        assert_matrix_case(
                            &format!("auth sch={sch} c={c} wrap={a}{b}"),
                            &input,
                            &val,
                            false,
                        );
                        total += 1;
                    }
                    for (qa, qb) in [("\"", "\""), ("'", "'"), ("\\\"", "\\\"")] {
                        let input = format!("{{{qa}{key}{qb}{sep}{qa}{sch}{val}{qb}, x}}");
                        assert_matrix_case(
                            &format!("authq sch={sch} c={c} q={qa}"),
                            &input,
                            &val,
                            false,
                        );
                        total += 1;
                    }
                }
            }
        }
    }

    // M1-185: Short credentials (`r`, `b`, `f`, `u`, `br`, `rb`, `z`, `7`, `x9`) under ALL 4 schemes × ALL wraps.
    for sch in ["Bearer", "Basic", "Token", "ApiKey"] {
        for w in ["r", "b", "f", "u", "br", "rb", "z", "7", "x9"] {
            for &(a, b) in WRAPS {
                let input = format!("{a}Authorization: {sch} {w}{b}");
                let out = redact(&input).unwrap().text;
                assert!(
                    out.contains("[REDACTED:"),
                    "M1-185 short auth leak: {input:?} -> {out:?}"
                );
                total += 1;
            }
        }
    }

    // Standalone Bearer + Cookie / Set-Cookie
    for c in &puncts {
        let val = format!("correct7horse{c}batterystaple");
        for &(a, b) in WRAPS {
            assert_matrix_case(
                &format!("bearer c={c} wrap={a}{b}"),
                &format!("{a}Bearer {val}{b}"),
                &val,
                false,
            );
            total += 1;
            if c != ";" {
                for p in [
                    "Cookie: a=",
                    "Cookie: x=1; a=",
                    "Set-Cookie: a=",
                    "Cookie=a=",
                ] {
                    assert_matrix_case(
                        &format!("cookie {p} c={c} wrap={a}{b}"),
                        &format!("{a}{p}{val}{b}"),
                        &val,
                        false,
                    );
                    total += 1;
                }
            }
        }
    }
    println!(
        "L1 matrix AUTH: {total} cases passed in {:.2}s",
        t0.elapsed().as_secs_f64()
    );
}

#[test]
fn r9_l1_single_form_matrix_curl() {
    let t0 = Instant::now();
    let puncts: Vec<String> = PUNCT
        .chars()
        .filter(|c| !"&()|;<>".contains(*c))
        .map(|c| c.to_string())
        .chain([String::new(), "\\ ".into(), "\\&".into(), "\\;".into()])
        .collect();
    let mut total = 0usize;
    let mut exc_curl_exe = 0usize;

    for cmd in ["curl", "/usr/bin/curl", "curl.exe", "sudo curl", "$ curl"] {
        // Explicit spec exception: `curl.exe` is deferred to M6 eval list (not in §3.5 curl list).
        let is_exe_exc = cmd == "curl.exe";
        for flag in [
            "-u ",
            "-u",
            "--user ",
            "--user=",
            "--proxy-user ",
            "--proxy-user=",
            "-U ",
            "-U",
        ] {
            for c in &puncts {
                let val = format!("alice:correct{c}horse");
                for (qa, qb) in [
                    ("", ""),
                    ("\"", "\""),
                    ("'", "'"),
                    ("$'", "'"),
                    ("", "\"\""),
                ] {
                    for pre in [
                        " ",
                        " -s ",
                        " -X POST ",
                        " -H 'A: b' ",
                        " \\\n ",
                        " \\\r\n ",
                    ] {
                        exc_curl_exe += usize::from(is_exe_exc);
                        let input = format!("{cmd}{pre}{flag}{qa}{val}{qb} https://h");
                        assert_matrix_case(
                            &format!("curl cmd={cmd} f={flag} c={c} q={qa}{qb}"),
                            &input,
                            &val,
                            is_exe_exc,
                        );
                        total += 1;
                    }
                }
            }
        }
    }

    // All 32 no-arg curl short options from `curl --help all` (incl. `-#`, `-:`, M1-186),
    // plus explicit exception `-b` (takes `<data|filename>` arg, so `-bu` is NOT a user cluster).
    for ch in "abfgijklnpqsvBGIJLMNORSVZ012346#:".chars() {
        let is_b_exc = ch == 'b';
        for u in ["u", "U"] {
            for sp in [" ", ""] {
                let val = "alice:correcthorse";
                let input = format!("curl -{ch}{u}{sp}{val} https://h");
                assert_matrix_case(&format!("cluster -{ch}{u}"), &input, val, is_b_exc);
                total += 1;
            }
        }
    }
    assert!(exc_curl_exe > 0);
    println!(
        "L1 matrix CURL: {total} cases passed in {:.2}s",
        t0.elapsed().as_secs_f64()
    );
}

#[test]
fn r9_l1_single_form_matrix_url() {
    let t0 = Instant::now();
    let schemes = [
        "http",
        "https",
        "postgres",
        "x",
        "git+ssh",
        "mongodb+srv",
        "s3.a-b",
        "averyveryverylongschemename",
    ];
    let users = [
        "", "u", "alice", "a.b", "a%40b", "a+b", "[sam]", "[", "a[1]", "u-1",
    ];
    let puncts: Vec<String> = PUNCT
        .chars()
        .filter(|c| !"<>".contains(*c))
        .map(|c| c.to_string())
        .chain([String::new(), "://".into()])
        .collect();
    let hosts = [
        "h",
        "h:80",
        "h/p",
        "h?x=1",
        "h#f",
        "[::1]:80/p",
        "127.0.0.1",
        "h/p@v1",
    ];
    let url_pre: &[(&str, &str)] = &[
        ("", ""),
        ("text ", " text"),
        ("\"", "\""),
        ("'", "'"),
        ("(", ")"),
        ("[", "]"),
        ("{", "}"),
        ("x://h/", ""),
        ("x://h/p?next=", ""),
        ("x://h,", ""),
        ("x://h|", ""),
        ("https://[::1]/p?u=", ""),
        ("https://[::1]:80/,", ""),
        ("https://h:80/,", ""),
        ("a://b@c/,", ""),
        ("key=", ""),
        ("git clone ", ""),
        ("中文", "。"),
    ];
    let mut total = 0usize;

    // 1. All users × all puncts × key prefixes (M1-183, M1-187).
    for user in users {
        for c in &puncts {
            let val = format!("correct{c}horse");
            for &(a, b) in url_pre {
                let input = format!("{a}https://{user}:{val}@h{b}");
                assert_matrix_case(
                    &format!("url user={user} c={c} pre={a}"),
                    &input,
                    &val,
                    false,
                );
                total += 1;
            }
        }
    }
    // 2. All schemes × all hosts × key users (M1-169, M1-183, M1-187).
    for sch in schemes {
        for host in hosts {
            for user in ["", "u", "[sam]", "["] {
                let val = "correct@horse";
                for &(a, b) in &[("", ""), ("x://h/p?next=", ""), ("https://[::1]/p?u=", "")] {
                    let input = format!("{a}{sch}://{user}:{val}@{host}{b}");
                    assert_matrix_case(
                        &format!("url sch={sch} u={user} h={host} pre={a}"),
                        &input,
                        val,
                        false,
                    );
                    total += 1;
                }
            }
        }
    }
    println!(
        "L1 matrix URL: {total} cases passed in {:.2}s",
        t0.elapsed().as_secs_f64()
    );
}
