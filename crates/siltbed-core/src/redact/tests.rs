//! Unit, regression, mutation-killing, 20k-case fuzz, and linearity tests for `redact` (§3.5).

use std::time::Instant;

use super::*;
use crate::model::QuotedSpan;

fn fake_pem_block() -> String {
    [
        "-----BEGIN RSA ",
        "PRIVATE KEY-----\n",
        "MIIEowIBAAKCAQEA0Z3VS5JJcds3xfn/ygWyF8PbnGy0AHB7Mhgw\n",
        "-----END RSA ",
        "PRIVATE KEY-----",
    ]
    .concat()
}

fn fake_unclosed_pem() -> String {
    [
        "prefix ",
        "-----BEGIN OPENSSH ",
        "PRIVATE KEY-----\n",
        "b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQ\n",
        "trailing line without end marker",
    ]
    .concat()
}

fn fake_secrets_samples() -> Vec<(RedactKind, String)> {
    vec![
        (RedactKind::PemPrivateKey, fake_pem_block()),
        (
            RedactKind::AwsAccessKey,
            ["AKIA", "IOSFODNN7EXAMPLE"].concat(),
        ),
        (
            RedactKind::GitHubToken,
            ["ghp_", "1234567890abcdef1234567890abcdef1234"].concat(),
        ),
        (
            RedactKind::GitLabToken,
            ["glpat-", "abcDEF1234567890_xyz98"].concat(),
        ),
        (
            RedactKind::OpenAiKey,
            ["sk-proj-", "aBcDeFgHiJkLmNoPqRsTuVwXyZ012345"].concat(),
        ),
        (
            RedactKind::AnthropicKey,
            ["sk-ant-api03-", "AbCdEfGhIjKlMnOpQrStUvWxYz012345"].concat(),
        ),
        (
            RedactKind::GoogleApiKey,
            ["AIza", "SyFakeKey0123456789abcdefghijklmnop"].concat(),
        ),
        (
            RedactKind::SlackToken,
            ["xoxb-", "1234567890-1234567890-AbCdEfGhIjKl"].concat(),
        ),
        (
            RedactKind::StripeKey,
            ["sk_live_", "51FakeStripeKey0123456789abcd"].concat(),
        ),
        (
            RedactKind::NpmToken,
            ["npm_", "AbCdEfGhIjKlMnOpQrStUvWxYz0123456789"].concat(),
        ),
        (
            RedactKind::Jwt,
            [
                "eyJhbGciOiJIUzI1NiJ9.",
                "eyJzdWIiOiIxMjM0NTY3ODkwIn0.",
                "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk",
            ]
            .concat(),
        ),
        (
            RedactKind::AuthHeader,
            ["Authorization: Bearer ", "tok_9f8e7d6c5b4a3210"].concat(),
        ),
        (
            RedactKind::UrlCredentials,
            [
                "https://",
                "deploy_user:Sup3rS3cretP4ss",
                "@git.example.com/repo.git",
            ]
            .concat(),
        ),
        (
            RedactKind::GenericSecret,
            ["my_api_key = ", "K9mP2xQ7vL4nR8wZ"].concat(),
        ),
    ]
}

#[test]
fn redacts_all_supported_secret_types_and_is_idempotent() {
    for (expected_kind, sample) in fake_secrets_samples() {
        let input = format!("前文 {sample} 后文");
        let first = redact(&input).unwrap();
        assert_eq!(
            first.redaction_count(),
            1,
            "failed to redact {expected_kind:?}"
        );
        assert!(
            first.text.contains(&expected_kind.placeholder()),
            "missing placeholder for {expected_kind:?}: {}",
            first.text
        );

        let second = redact(&first.text).unwrap();
        assert_eq!(
            second.text, first.text,
            "not idempotent for {expected_kind:?}"
        );
        assert_eq!(
            second.redaction_count(),
            0,
            "second pass unexpectedly matched for {expected_kind:?}"
        );
    }
}

#[test]
fn m1_06_catches_all_previously_missed_credential_forms() {
    let r1 = redact(&["Authorization: Basic ", "YTpi"].concat()).unwrap();
    assert_eq!(r1.text, "Authorization: Basic [REDACTED:auth_header]");
    assert_eq!(redact(&r1.text).unwrap().text, r1.text);

    let r2 = redact(&["https://", ":abcd1234", "@example.org/repo"].concat()).unwrap();
    assert_eq!(
        r2.text,
        "https://[REDACTED:url_credentials]@example.org/repo"
    );
    assert_eq!(redact(&r2.text).unwrap().text, r2.text);

    let r3 = redact(&["password=", "$aB8cD9eF0gH1"].concat()).unwrap();
    assert_eq!(r3.text, "password=[REDACTED:generic_secret]");
    assert_eq!(redact(&r3.text).unwrap().text, r3.text);

    let r4 = redact(&["password=\"", "correct horse battery staple 123!", "\""].concat()).unwrap();
    assert_eq!(r4.text, "password=\"[REDACTED:generic_secret]\"");
    assert_eq!(redact(&r4.text).unwrap().text, r4.text);

    let r5 = redact(&["password=\"", "[REDACTED:fake]", "aB8cD9eF0gH1\""].concat()).unwrap();
    assert_eq!(r5.text, "password=\"[REDACTED:generic_secret]\"");
    assert_eq!(redact(&r5.text).unwrap().text, r5.text);

    let pem = [
        "-----BEGIN note ",
        "-----BEGIN ",
        "PRIVATE KEY-----\n",
        "MIIEowIBAAKCAQEA0Z3VS5JJcds3xfn\n",
        "-----END ",
        "PRIVATE KEY-----",
    ]
    .concat();
    let r6 = redact(&pem).unwrap();
    assert_eq!(r6.text, "-----BEGIN note [REDACTED:pem_private_key]");
    assert_eq!(redact(&r6.text).unwrap().text, r6.text);
}

#[test]
fn generic_secret_excludes_spec_exempt_placeholders_and_low_entropy() {
    let safe = [
        "API_KEY = ${MY_API_KEY_VALUE}",
        "API_KEY = $(get_api_key_cmd)",
        "API_KEY = $MY_API_KEY_VALUE",
        "password = <your-secret-password>",
        "secret_key = xxxxxxxxxxxxxxxx",
        "token = ****************",
        "api_token = aaaaaaaaaaaa",
        "password = short123",
        "password = [REDACTED:generic_secret]",
    ]
    .join("\n");

    let res = redact(&safe).unwrap();
    assert_eq!(res.redaction_count(), 0);
    assert_eq!(res.text, safe);
}

#[test]
fn unclosed_pem_private_key_redacts_to_end_of_text() {
    let input = fake_unclosed_pem();
    let res = redact(&input).unwrap();
    assert_eq!(res.text, "prefix [REDACTED:pem_private_key]");
    assert_eq!(redact(&res.text).unwrap().text, res.text);
}

#[test]
fn m1_15_long_credentials_never_leak_tail() {
    let mut text = "a ".repeat(128 * 1024);
    text.push_str("Authorization: Bearer ");
    text.push_str(&"x".repeat(12_000));
    text.push_str("LEAKTAIL after");

    let res = redact(&text).unwrap();
    assert!(!res.text.contains("LEAKTAIL"));
    assert!(
        res.text
            .ends_with("Authorization: Bearer [REDACTED:auth_header] after")
    );
    assert_eq!(redact(&res.text).unwrap().text, res.text);

    let long_gh = ["ghp_", &"a".repeat(1_000), "TAIL999"].concat();
    let res_gh = redact(&format!("tok {long_gh} end")).unwrap();
    assert_eq!(res_gh.text, "tok [REDACTED:github_token] end");

    let long_url = [
        "https://user:",
        &"p".repeat(1_000),
        "SECRETEND@example.com/a",
    ]
    .concat();
    let res_url = redact(&long_url).unwrap();
    assert_eq!(
        res_url.text,
        "https://[REDACTED:url_credentials]@example.com/a"
    );
}

#[test]
fn m1_16_composite_secrets_and_random_concatenations_are_strictly_idempotent() {
    let low_ent_gh = ["password=\"abc-ghp_", &"a".repeat(36), "\""].concat();
    let p1 = redact(&low_ent_gh).unwrap();
    let p2 = redact(&p1.text).unwrap();
    assert_eq!(p1.text, p2.text);
    assert!(!p1.text.contains(&"a".repeat(36)));

    let high_ent_prefix = ["password=\"K9mP2xQ7vL4n-ghp_", &"a".repeat(36), "\""].concat();
    let h1 = redact(&high_ent_prefix).unwrap();
    let h2 = redact(&h1.text).unwrap();
    assert_eq!(h1.text, h2.text);
    assert_eq!(h1.text, "password=\"[REDACTED:generic_secret]\"");

    let pem_in_pw = [
        "password=\"abc",
        "-----BEGIN ",
        "PRIVATE KEY-----BODY-----END ",
        "PRIVATE KEY-----\"",
    ]
    .concat();
    let pm1 = redact(&pem_in_pw).unwrap();
    let pm2 = redact(&pm1.text).unwrap();
    assert_eq!(pm1.text, pm2.text);

    let mut seed: u64 = 0x5117_BED0_1616_CAFE;
    let mut next = || -> usize {
        seed ^= seed >> 12;
        seed ^= seed << 25;
        seed ^= seed >> 27;
        usize::try_from(seed.wrapping_mul(0x2545_F491_4F6C_DD1D)).unwrap_or(0)
    };

    let pieces: Vec<String> = vec![
        "normal text ".into(),
        "password=\"".into(),
        "\" ".into(),
        "secret=".into(),
        "Authorization: Bearer ".into(),
        ["ghp_", &"a".repeat(36)].concat(),
        ["AKIA", "IOSFODNN7EXAMPLE"].concat(),
        ["https://", ":pAss12345678", "@host.test/p"].concat(),
        "K9mP2xQ7vL4nR8wZ".into(),
        "abc-".into(),
        " ".into(),
        "\n".into(),
        "[REDACTED:github_token]".into(),
        "[REDACTED:fake]".into(),
        "{\"Authorization\": \"Bearer ".into(),
        "\"}\n".into(),
        "密码：".into(),
        "fix_".into(),
        ["AIza", &"A".repeat(34), "-"].concat(),
        "${PWD:-Zx9kQ2vLm8RtY4w}".into(),
        "Bearer ".into(),
        "f'Bearer ".into(),
        "curl -u admin:".into(),
        "Cookie: sid=".into(),
        "Set-Cookie: sid=".into(),
        "; Path=/; HttpOnly\n".into(),
    ];

    for _ in 0..300 {
        let count = 2 + (next() % 8);
        let mut s = String::new();
        for _ in 0..count {
            s.push_str(&pieces[next() % pieces.len()]);
        }
        let r1 = redact(&s).unwrap();
        let r2 = redact(&r1.text).unwrap();
        assert_eq!(r1.text, r2.text, "non-idempotent on input: {s:?}");
        assert_eq!(r2.redaction_count(), 0);
    }
}

#[test]
fn m1_17_adversarial_64kib_repeated_inputs_finish_within_budget() {
    use std::time::Duration;
    let _perf_guard = crate::PERF_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _ = redact("warmup").unwrap();
    let ceiling = Duration::from_secs(10);

    let cases = [
        "-----BEGIN X-----".repeat(4_000),
        "password=".repeat(8_000),
        format!("password=\"{}", "a".repeat(65_536)),
        format!("{}@", "https://".repeat(8_192)),
        "Authorization: Bearer ".repeat(3_000),
        "Authorization: ".repeat(4_500),
        "token: string = ".repeat(4_000),
        "sk-".repeat(22_000),
        "Bearer ".repeat(8_000),
        "curl -u ".repeat(7_000),
        "Cookie: a=b; ".repeat(5_000),
        "Cookie: a=Cookie:; ".repeat(3_500),
        format!("password={}", "[REDACTED:".repeat(6_500)),
    ];

    for (idx, input) in cases.iter().enumerate() {
        let start = Instant::now();
        let res = redact(input).unwrap();
        let elapsed = start.elapsed();
        assert!(elapsed < ceiling, "case {idx} took {elapsed:?} (>= 10s)");
        assert_eq!(redact(&res.text).unwrap().text, res.text);
    }
}

#[test]
fn offset_map_preserves_char_spans_and_expands_intersecting_spans() {
    let secret = ["AKIA", "IOSFODNN7EXAMPLE"].concat();
    let input = format!("前文测试{secret}后文测试");
    let res = redact(&input).unwrap();
    let chars: Vec<char> = res.text.chars().collect();
    let slice = |s: QuotedSpan| -> String { chars[s.char_start..s.char_end].iter().collect() };

    let before = res.offset_map.map_span(QuotedSpan::new(0, 4));
    assert_eq!(before, QuotedSpan::new(0, 4));
    assert_eq!(slice(before), "前文测试");

    let after = res.offset_map.map_span(QuotedSpan::new(24, 28));
    assert_eq!(after, QuotedSpan::new(29, 33));
    assert_eq!(slice(after), "后文测试");

    let inside = res.offset_map.map_span(QuotedSpan::new(8, 12));
    assert_eq!(inside, QuotedSpan::new(4, 29));
    assert_eq!(slice(inside), "[REDACTED:aws_access_key]");

    let left_overlap = res.offset_map.map_span(QuotedSpan::new(2, 10));
    assert_eq!(left_overlap, QuotedSpan::new(2, 29));
    assert_eq!(slice(left_overlap), "测试[REDACTED:aws_access_key]");

    let right_overlap = res.offset_map.map_span(QuotedSpan::new(20, 26));
    assert_eq!(right_overlap, QuotedSpan::new(4, 31));
    assert_eq!(slice(right_overlap), "[REDACTED:aws_access_key]后文");

    let around = res.offset_map.map_span(QuotedSpan::new(2, 26));
    assert_eq!(around, QuotedSpan::new(2, 31));
    assert_eq!(slice(around), "测试[REDACTED:aws_access_key]后文");
}

fn m1_38_auth_and_generic_cases(sec: &str) -> Vec<(&'static str, String, String)> {
    let s = sec.to_string();
    let b64_eq = ["abcDEF", "123456=="].concat();
    let spaces20 = " ".repeat(20);
    let spaces40 = " ".repeat(40);
    vec![
        ("unclosed_quote", format!("password=\"{sec}"), s.clone()),
        (
            "unclosed_quote_nl",
            format!("password=\"{sec}\nnext"),
            s.clone(),
        ),
        (
            "escaped_json",
            format!("{{\\\"password\\\":\\\"{sec}\\\"}}"),
            s.clone(),
        ),
        (
            "json_auth",
            format!("{{\"Authorization\": \"Bearer {sec}\"}}"),
            s.clone(),
        ),
        (
            "escaped_json_auth",
            format!("{{\\\"Authorization\\\": \\\"Bearer {sec}\\\"}}"),
            s.clone(),
        ),
        (
            "backtick_auth",
            format!("headers: {{ Authorization: `Bearer {sec}` }}"),
            s.clone(),
        ),
        (
            "subscript_auth",
            format!("headers[\"Authorization\"] = \"Bearer {sec}\""),
            s.clone(),
        ),
        (
            "curl_auth",
            format!("curl -H 'Authorization: Bearer {sec}'"),
            s.clone(),
        ),
        ("auth_no_scheme", format!("Authorization: {sec}"), s.clone()),
        ("fullwidth_colon_zh", format!("密码：{sec}"), s.clone()),
        ("fullwidth_colon_en", format!("token：{sec}"), s.clone()),
        ("fullwidth_eq_en", format!("password＝{sec}"), s.clone()),
        ("zh_is_sep", format!("密码是{sec}"), s.clone()),
        ("zh_wei_sep", format!("密钥为{sec}"), s.clone()),
        (
            "quoted_zh_key",
            format!("{{\"密码\":\"{sec}\"}}"),
            s.clone(),
        ),
        ("walrus_sep", format!("token := \"{sec}\""), s.clone()),
        ("arrow_sep", format!("secret => {sec}"), s.clone()),
        (
            "typed_string_eq",
            format!("const token: string = \"{sec}\""),
            s.clone(),
        ),
        (
            "colon_eq_suffix_secret",
            format!("password: {b64_eq}"),
            b64_eq,
        ),
        ("cli_flag", format!("mysql --password {sec}"), s.clone()),
        (
            "many_spaces_generic",
            format!("password={spaces20}{sec}"),
            s.clone(),
        ),
        (
            "many_spaces_auth",
            format!("Authorization: Bearer {spaces40}{sec}"),
            s,
        ),
    ]
}

fn m1_38_url_and_token_cases(sec: &str) -> Vec<(&'static str, String, String)> {
    let s = sec.to_string();
    let aws = ["AKIA", "IOSFODNN7EXAMPLE"].concat();
    let goog_hyphen = ["AIza", &"A".repeat(34), "-"].concat();
    vec![
        (
            "url_user_only",
            format!("https://{sec}@github.com/a/b"),
            s.clone(),
        ),
        (
            "url_pw_slash",
            format!("postgres://u:{sec}/x@h/db"),
            s.clone(),
        ),
        (
            "url_pw_semicolon",
            format!("https://u:abc;{sec}@server/db"),
            s.clone(),
        ),
        (
            "comma_pw",
            format!("password={},{}", &sec[..5], &sec[5..]),
            sec[5..].to_string(),
        ),
        (
            "quoted_escaped_inner",
            format!("password=\"ab\\\"{sec}\""),
            s.clone(),
        ),
        ("underscore_before_aws", format!("fix_{aws}"), aws),
        (
            "google_key_trailing_hyphen",
            goog_hyphen.clone(),
            goog_hyphen,
        ),
        (
            "shell_default_fallback",
            format!("password=${{PWD:-{sec}}}"),
            s,
        ),
    ]
}

#[test]
fn m1_38_table_redacts_all_new_syntax_variants_and_stays_idempotent() {
    let sec = ["Zx9", "kQ2vLm8RtY4w"].concat();
    let mut cases = m1_38_auth_and_generic_cases(&sec);
    cases.extend(m1_38_url_and_token_cases(&sec));
    for (name, input, forbidden) in cases {
        let r1 = redact(&input).unwrap();
        assert!(
            !r1.text.contains(&forbidden),
            "case {name} leaked secret: {input:?} -> {:?}",
            r1.text
        );
        assert!(r1.redaction_count() >= 1, "case {name} had zero redactions");
        let r2 = redact(&r1.text).unwrap();
        assert_eq!(
            r2.text, r1.text,
            "case {name} not idempotent: {:?} -> {:?}",
            r1.text, r2.text
        );
        assert_eq!(r2.redaction_count(), 0, "case {name} re-redacted on pass 2");
    }
}

#[test]
fn m1_38_table_does_not_false_positive_benign_inputs() {
    let benign = [
        (
            "npm_registry_scoped_pkg",
            "http://localhost:4873/@scope/pkg",
        ),
        ("git_scp_remote", "git@github.com:a/b.git"),
        ("ssh_short_user", "ssh://git@host/x"),
        ("zh_instruction_prose", "密码：请在登录页输入"),
        ("zh_instruction_space", "密码： 请在登录页输入并确认"),
        ("ts_type_decl_only", "token: string"),
        ("ts_interface_field", "interface Cfg { api_key: string; }"),
        ("env_var_brace_ident", "password=${MY_API_KEY_VALUE}"),
        ("env_var_dotted_ident", "password=${app.db.password}"),
        ("env_var_upper", "password=$MY_SECRET_TOKEN"),
        ("cmd_sub_placeholder", "password=$(get_secret_cmd)"),
        ("angle_placeholder", "password=<your-secret-here>"),
        ("masked_stars", "password=****************"),
        ("http_path_at_sign", "https://example.com/packages/@org/pkg"),
    ];

    for (name, input) in benign {
        let res = redact(input).unwrap();
        assert_eq!(
            res.text, input,
            "false positive on {name}: {input:?} -> {:?}",
            res.text
        );
        assert_eq!(res.redaction_count(), 0, "unexpected redaction on {name}");
    }
}

fn m1_54_leak_cases(sec: &str) -> Vec<(&'static str, String, String)> {
    let dotted_with_digits = ["Zx9k.", "Q2vLm8RtY4w"].concat();
    vec![
        (
            "standalone_bearer",
            format!("use Bearer {sec} for api"),
            sec.to_string(),
        ),
        (
            "standalone_bearer_cjk_punct",
            format!("请携带 Bearer {sec}。"),
            sec.to_string(),
        ),
        (
            "python_fstring_bearer_standalone",
            format!("hdr = f'Bearer {sec}'"),
            sec.to_string(),
        ),
        (
            "python_fstring_auth_header",
            format!("headers = {{\"Authorization\": f'Bearer {sec}'}}"),
            sec.to_string(),
        ),
        (
            "python_rstring_password",
            format!("password = r\"{sec}\""),
            sec.to_string(),
        ),
        (
            "python_bstring_secret",
            format!("secret = b'{sec}'"),
            sec.to_string(),
        ),
        (
            "curl_u_user_pass",
            format!("curl -u admin:{sec} https://api.example.com"),
            sec.to_string(),
        ),
        (
            "curl_long_user_flag",
            format!("curl -X POST --user admin:{sec} https://api.example.com"),
            sec.to_string(),
        ),
        (
            "curl_long_user_eq_quoted",
            format!("curl --user=\"admin:{sec}\" https://api.example.com"),
            sec.to_string(),
        ),
        (
            "curl_u_attached_short_pass",
            ["curl -uadmin:", "s3cr3t!", " https://api.example.com"].concat(),
            "s3cr3t!".into(),
        ),
        (
            "curl_u_token_empty_pass",
            format!("curl -u {sec}: https://api.example.com"),
            sec.to_string(),
        ),
        (
            "cookie_header",
            format!("Cookie: theme=dark; sid={sec}; lang=zh"),
            sec.to_string(),
        ),
        (
            "set_cookie_header",
            format!("Set-Cookie: sid={sec}; Path=/; HttpOnly; Secure; SameSite=Strict"),
            sec.to_string(),
        ),
        (
            "curl_cookie_header",
            format!("curl -H 'Cookie: sid={sec}' https://example.com"),
            sec.to_string(),
        ),
        (
            "json_cookie_header",
            format!("{{\"Cookie\": \"sid={sec}\"}}"),
            sec.to_string(),
        ),
        (
            "dotted_secret_with_digits",
            format!("token = {dotted_with_digits}"),
            dotted_with_digits,
        ),
    ]
}

#[test]
fn m1_54_table_redacts_bearer_curl_cookie_python_prefix_and_dotted_digits() {
    let sec = ["Zx9", "kQ2vLm8RtY4w"].concat();
    for (name, input, forbidden) in m1_54_leak_cases(&sec) {
        let r1 = redact(&input).unwrap();
        assert!(
            !r1.text.contains(&forbidden),
            "case {name} leaked secret: {input:?} -> {:?}",
            r1.text
        );
        assert!(r1.redaction_count() >= 1, "case {name} had zero redactions");
        let r2 = redact(&r1.text).unwrap();
        assert_eq!(
            r2.text, r1.text,
            "case {name} not idempotent: {:?} -> {:?}",
            r1.text, r2.text
        );
        assert_eq!(r2.redaction_count(), 0, "case {name} re-redacted on pass 2");
    }

    let sc = redact(&format!("Set-Cookie: sid={sec}; Path=/; HttpOnly")).unwrap();
    assert_eq!(
        sc.text,
        "Set-Cookie: sid=[REDACTED:auth_header]; Path=/; HttpOnly"
    );
}

#[test]
fn m1_54_table_does_not_false_positive_code_expressions_and_paths() {
    let benign = [
        (
            "func_call_empty_args",
            "token = getAccessTokenFromStorage()",
        ),
        ("dotted_config_attr", "self.token = config.auth_token"),
        ("dotted_env_path", "apiKey: process.env.OPENAI_API_KEY"),
        ("rust_typed_ctor", "let token: String = String::new()"),
        (
            "method_call_with_ident_arg",
            "tokenizer = AutoTokenizer.from_pretrained(model_name)",
        ),
        (
            "fs_path_password_file",
            "password_file: /etc/siltbed/password.txt",
        ),
        ("python_fstring_var", "hdr = f'Bearer {access_token_var}'"),
        (
            "curl_user_env_var",
            "curl -u admin:$API_PASSWORD https://example.com",
        ),
        (
            "curl_user_no_pass",
            "curl -u deploy_service_account https://example.com",
        ),
        (
            "cookie_short_values",
            "Cookie: theme=dark; lang=en-US; tz=UTC",
        ),
        (
            "set_cookie_metadata_only",
            "Set-Cookie: theme=dark; Domain=sub.example.com; Expires=Wed, 21 Oct 2026 07:28:00 GMT; Path=/account/settings",
        ),
        ("bearer_prose", "the bearer of this certificate"),
    ];

    for (name, input) in benign {
        let res = redact(input).unwrap();
        assert_eq!(
            res.text, input,
            "false positive on {name}: {input:?} -> {:?}",
            res.text
        );
        assert_eq!(res.redaction_count(), 0, "unexpected redaction on {name}");
    }
}

#[test]
fn returns_error_on_budget_or_input_size_exceeded() {
    let cfg = RedactorConfig {
        regex_size_limit: 10,
        regex_dfa_size_limit: 10,
        ..RedactorConfig::default()
    };
    let err = redact_with_config("normal text", cfg).unwrap_err();
    assert!(matches!(err, RedactError::RuleCompileFailed { .. }));

    let small_cfg = RedactorConfig {
        max_input_bytes: 16,
        ..RedactorConfig::default()
    };
    let err_big = redact_with_config("01234567890123456789", small_cfg).unwrap_err();
    assert!(matches!(err_big, RedactError::InputTooLarge { .. }));
}

// ============================================================================
// Round 4 regression tests (M1-80..M1-90, M1-99..M1-101, M1-104, M1-105)
// ============================================================================

fn m1_80_to_m1_82_cases(sec: &str) -> Vec<(&'static str, String, String)> {
    vec![
        (
            "m1_80_api_key_zh",
            format!("API密钥是{sec}"),
            "API密钥是[REDACTED:generic_secret]".into(),
        ),
        (
            "m1_80_api_pw_zh",
            format!("API密码为{sec}"),
            "API密码为[REDACTED:generic_secret]".into(),
        ),
        (
            "m1_80_baidu_key_zh",
            format!("百度API密钥：{sec}"),
            "百度API密钥：[REDACTED:generic_secret]".into(),
        ),
        (
            "m1_80_kouling_zh",
            format!("登录口令：{sec}"),
            "登录口令：[REDACTED:generic_secret]".into(),
        ),
        (
            "m1_81_cn_dquote",
            format!("密码是“{sec}”"),
            "密码是“[REDACTED:generic_secret]”".into(),
        ),
        (
            "m1_81_cn_corner",
            format!("密码是「{sec}」"),
            "密码是「[REDACTED:generic_secret]」".into(),
        ),
        (
            "m1_81_cn_white_corner",
            format!("密码是『{sec}』"),
            "密码是『[REDACTED:generic_secret]』".into(),
        ),
        (
            "m1_81_fullwidth_space",
            format!("密码：\u{3000}{sec}"),
            "密码：\u{3000}[REDACTED:generic_secret]".into(),
        ),
        (
            "m1_82_compact_1",
            format!("token=1,password=\"{sec}\""),
            "token=1,password=\"[REDACTED:generic_secret]\"".into(),
        ),
        (
            "m1_82_compact_2",
            format!("token=None,password=\"{sec}\""),
            "token=None,password=\"[REDACTED:generic_secret]\"".into(),
        ),
        (
            "m1_82_compact_3",
            format!("password=x,token=\"{sec}\""),
            "password=x,token=\"[REDACTED:generic_secret]\"".into(),
        ),
    ]
}

fn m1_83_to_m1_104_cases(sec: &str, digest_resp: &str) -> Vec<(&'static str, String, String)> {
    vec![
        (
            "m1_83_curl_dquote_pass",
            format!("curl -u dev:\"{sec}\""),
            "curl -u [REDACTED:auth_header]".into(),
        ),
        (
            "m1_83_curl_squote_pass",
            format!("curl -u dev:'{sec}'"),
            "curl -u [REDACTED:auth_header]".into(),
        ),
        (
            "m1_83_curl_escaped_space",
            format!("curl -u dev:{sec}\\ Q9"),
            "curl -u [REDACTED:auth_header]".into(),
        ),
        (
            "m1_85_auth_comma",
            format!("Authorization, \"{sec}\""),
            "Authorization, \"[REDACTED:auth_header]\"".into(),
        ),
        (
            "m1_86_cookie_secure",
            format!("Cookie: secure={sec}"),
            "Cookie: secure=[REDACTED:auth_header]".into(),
        ),
        (
            "m1_86_cookie_path",
            format!("Cookie: auth={sec}; path={sec}"),
            "Cookie: auth=[REDACTED:auth_header]; path=[REDACTED:auth_header]".into(),
        ),
        (
            "m1_86_set_cookie_first_path",
            format!("Set-Cookie: Path={sec}; Secure"),
            "Set-Cookie: Path=[REDACTED:auth_header]; Secure".into(),
        ),
        (
            "m1_87_url_pw_scheme_sep",
            format!("https://user:p://w{sec}@host.invalid"),
            "https://[REDACTED:url_credentials]@host.invalid".into(),
        ),
        (
            "m1_104_digest_line",
            format!("Authorization: Digest username=\"demo\",response=\"{digest_resp}\""),
            "Authorization: Digest [REDACTED:auth_header]".into(),
        ),
    ]
}

#[test]
fn m1_80_to_m1_87_and_m1_104_regressions_redact_and_stay_idempotent() {
    let sec = ["Z3x7", "Bn9Qa6Lm"].concat();
    let digest_resp = ["0123456789abcdef", "0123456789abcdef"].concat();
    let mut cases = m1_80_to_m1_82_cases(&sec);
    cases.extend(m1_83_to_m1_104_cases(&sec, &digest_resp));
    for (name, input, expected) in cases {
        let r1 = redact(&input).unwrap();
        assert_eq!(r1.text, expected, "mismatch on {name}");
        assert!(!r1.text.contains(&sec), "leaked secret on {name}");
        assert!(!r1.text.contains(&digest_resp), "leaked digest on {name}");
        let r2 = redact(&r1.text).unwrap();
        assert_eq!(r2.text, r1.text, "non-idempotent on {name}");
        assert_eq!(r2.redaction_count(), 0);
    }
}

#[test]
fn m1_84_jwt_payload_any_length_is_redacted() {
    let hdr = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9";
    let sig = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
    for payload_len in [4usize, 11, 14, 2_104, 40_011] {
        let payload = "B".repeat(payload_len);
        let jwt = format!("{hdr}.{payload}.{sig}");
        let input = format!("tok {jwt} end");
        let r1 = redact(&input).unwrap();
        assert_eq!(
            r1.text, "tok [REDACTED:jwt] end",
            "failed to redact JWT with payload_len={payload_len}"
        );
        let r2 = redact(&r1.text).unwrap();
        assert_eq!(r2.text, r1.text);
    }
}

#[test]
fn m1_88_fixed_point_composite_secrets_and_composed_offset_map() {
    let sec = ["Z3x7", "Bn9Qa6Lm"].concat();
    let gh = ["ghp_", &"a".repeat(36)].concat();

    // Case 1: Cookie value containing vendor token + qualifying suffix
    let c1 = format!("Cookie: sid={gh}.{sec}");
    let r1 = redact(&c1).unwrap();
    assert_eq!(r1.text, "Cookie: sid=[REDACTED:auth_header]");
    assert!(!r1.text.contains(&sec));
    assert_eq!(redact(&r1.text).unwrap().text, r1.text);
    // Verify composed OffsetMap maps prefix and redacted tail accurately.
    let c1_chars: Vec<char> = r1.text.chars().collect();
    let (p_s, p_e) = r1.offset_map.map_char_range(0, 12);
    assert_eq!(
        c1_chars[p_s..p_e].iter().collect::<String>(),
        "Cookie: sid="
    );
    let (v_s, v_e) = r1.offset_map.map_char_range(12, c1.chars().count());
    assert_eq!(
        c1_chars[v_s..v_e].iter().collect::<String>(),
        "[REDACTED:auth_header]"
    );

    // Case 2: password=https://u:p;w@host.invalid
    let c2 = ["password=https://", "u:p;w", "@host.invalid"].concat();
    let r2 = redact(&c2).unwrap();
    assert_eq!(r2.text, "password=[REDACTED:generic_secret]");
    assert_eq!(redact(&r2.text).unwrap().text, r2.text);

    // Case 3: https://x-G@host.invalid
    let c3 = format!("https://x-{gh}@host.invalid");
    let r3 = redact(&c3).unwrap();
    assert!(!r3.text.contains(&gh));
    assert_eq!(redact(&r3.text).unwrap().text, r3.text);
}

#[test]
fn m1_89_curl_with_form_feed_terminates_and_redacts() {
    let input = ["curl -u ", "dev:abc", "\u{000C} next"].concat();
    let res = redact(&input).unwrap();
    assert_eq!(res.text, "curl -u [REDACTED:auth_header]\u{000C} next");
    assert_eq!(redact(&res.text).unwrap().text, res.text);
}

#[test]
fn m1_99_m1_100_m1_101_m1_105_false_positives_and_word_segment_suffixes() {
    let sec = ["Z3x7", "Bn9Qa6Lm"].concat();
    let benign = [
        // M1-99: function calls with string args or multiple args
        ("m1_99_rust_env_var", "api_key = std::env::var(\"KEY\")"),
        (
            "m1_99_multi_arg_call",
            "token = createSessionToken(user, scope)",
        ),
        (
            "m1_99_pretrained_str",
            "tokenizer = AutoTokenizer.from_pretrained(\"demo\")",
        ),
        // M1-100: word-segment excluded key suffixes + relative/home paths
        (
            "m1_100_token_url",
            "token_url = https://example.invalid/oauth",
        ),
        (
            "m1_100_camel_url",
            "tokenUrl = https://example.invalid/oauth",
        ),
        (
            "m1_100_pw_file_rel",
            "password_file = ./config/local/password.txt",
        ),
        (
            "m1_100_pw_rel_path",
            "password = ./config/local/password.txt",
        ),
        (
            "m1_100_pw_home_path",
            "password = ~/config/local/password.txt",
        ),
        ("m1_100_token_count", "token_count: 123456789012"),
        ("m1_100_token_id", "tokenID: 123456789012"),
        // M1-101: prose without digits on non-password keys + Chinese prose on password
        ("m1_101_auth_failed", "token: authentication failed"),
        ("m1_101_config_word", "token: configuration"),
        (
            "m1_101_cn_prose_quoted",
            "密码=\"请在登录时使用验证器获取动态口令\"",
        ),
        (
            "m1_101_standalone_bearer_prose",
            "use Bearer authentication for api",
        ),
        // M1-105: IPv6 bracketed host literal
        ("m1_105_ipv6_localhost", "https://[::1]:8080/@org/pkg"),
    ];

    for (name, input) in benign {
        let res = redact(input).unwrap();
        assert_eq!(res.text, input, "false positive on {name}: {:?}", res.text);
        assert_eq!(res.redaction_count(), 0, "unexpected count on {name}");
    }

    // Counter-examples verifying suffixes are matched by word segment, not substring:
    // `secret_squid` ends in `squid` (NOT `id`) -> MUST still redact!
    let squid_in = format!("secret_squid = {sec}");
    let squid_res = redact(&squid_in).unwrap();
    assert_eq!(squid_res.text, "secret_squid = [REDACTED:generic_secret]");

    // Function call containing a real high-entropy digit-bearing secret argument -> MUST redact!
    let call_sec_in = format!("api_key = Secret::new(\"{sec}\")");
    let call_sec_res = redact(&call_sec_in).unwrap();
    assert_eq!(
        call_sec_res.text,
        "api_key = Secret::new(\"[REDACTED:generic_secret]\")"
    );

    // Password-class key WITHOUT digits still redacts (unlike `token: authentication`).
    let pw_no_digits = ["password=\"", "correct horse battery staple!", "\""].concat();
    let pw_res = redact(&pw_no_digits).unwrap();
    assert_eq!(pw_res.text, "password=\"[REDACTED:generic_secret]\"");
}

// ============================================================================
// D1 mutation-killing boundary tests (m1-review-text-1.md §3)
// ============================================================================

#[test]
fn d1_boundary_aws_extension_pem_label_backslash_depth_and_secret_length() {
    // 1. AWS token must NOT swallow trailing `_` or `-` (RightExtension::Alnum).
    let aws = ["AKIA", "IOSFODNN7EXAMPLE"].concat();
    let r_under = redact(&format!("{aws}_suffix")).unwrap();
    assert_eq!(r_under.text, "[REDACTED:aws_access_key]_suffix");
    let r_hyphen = redact(&format!("{aws}-suffix")).unwrap();
    assert_eq!(r_hyphen.text, "[REDACTED:aws_access_key]-suffix");

    // 2. PEM label length boundary: 63 & 64 bytes redact, 65 bytes do NOT redact.
    let suffix = " PRIVATE KEY"; // 12 bytes
    for (prefix_len, should_redact) in [(51usize, true), (52, true), (53, false)] {
        let label = format!("{}{suffix}", "A".repeat(prefix_len));
        assert_eq!(label.len(), prefix_len + 12);
        let pem = format!("-----BEGIN {label}-----\nBODY\n-----END {label}-----");
        let res = redact(&pem).unwrap();
        if should_redact {
            assert_eq!(
                res.text,
                "[REDACTED:pem_private_key]",
                "len={}",
                label.len()
            );
        } else {
            assert_eq!(
                res.text,
                pem,
                "len={} should exceed 64-byte limit",
                label.len()
            );
        }
    }

    // 3. Closing quote backslash depth `<= open_bs` (NOT `==`):
    //    opening `\"` (1 backslash) closed by bare `"` (0 backslashes) must preserve `"}`.
    let sec = ["Z3x7", "Bn9Qa6Lm"].concat();
    let mixed_bs = format!("{{\\\"password\\\": \\\"{sec}\"}}");
    let r_bs = redact(&mixed_bs).unwrap();
    assert_eq!(
        r_bs.text,
        "{\\\"password\\\": \\\"[REDACTED:generic_secret]\"}"
    );

    // 4. Generic password length boundary: 11 chars NOT redacted, 12 & 13 chars redacted.
    let len11 = ["Z3x7", "Bn9Qa6L"].concat();
    let len12 = ["Z3x7", "Bn9Qa6Lm"].concat();
    let len13 = ["Z3x7", "Bn9Qa6LmP"].concat();
    assert_eq!(len11.len(), 11);
    assert_eq!(len12.len(), 12);
    assert_eq!(len13.len(), 13);
    assert_eq!(
        redact(&format!("password={len11}"))
            .unwrap()
            .redaction_count(),
        0
    );
    assert_eq!(
        redact(&format!("password={len12}")).unwrap().text,
        "password=[REDACTED:generic_secret]"
    );
    assert_eq!(
        redact(&format!("password={len13}")).unwrap().text,
        "password=[REDACTED:generic_secret]"
    );
}

// ============================================================================
// D3: 20,000-case fixed-seed random redaction fuzz test (idempotency + zero leak)
// ============================================================================

struct FuzzFrag {
    text: String,
    planted_secret: Option<String>,
}

fn fuzz_frag(text: impl Into<String>, planted: Option<String>) -> FuzzFrag {
    FuzzFrag {
        text: text.into(),
        planted_secret: planted,
    }
}

fn build_d3_fuzz_fragments() -> Vec<FuzzFrag> {
    let s1 = ["Z3x7", "Bn9Qa6Lm"].concat();
    let s2 = ["K9mP", "2xQ7vL4nR8wZ"].concat();
    let aws = ["AKIA", "IOSFODNN7EXAMPLE"].concat();
    let gh = ["ghp_", &"a".repeat(36)].concat();
    let goog = ["AIza", &"B".repeat(34), "-"].concat();
    let jwt = [
        "eyJhbGciOiJIUzI1NiJ9.",
        "eyJ2IjoiMTIzIn0.",
        "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk",
    ]
    .concat();
    let digest = ["f0e1d2c3b4a59687", "78695a4b3c2d1e0f"].concat();
    let pem_body = ["MIIEowIBAAKCAQEA0Z3VS5JJ", "cds3xfn"].concat();
    let pem = [
        "-----BEGIN RSA ",
        "PRIVATE KEY-----\n",
        &pem_body,
        "\n-----END RSA ",
        "PRIVATE KEY-----",
    ]
    .concat();

    let mut out = vec![
        fuzz_frag("hello world", None),
        fuzz_frag("普通中文说明", None),
        fuzz_frag("[REDACTED:", None),
        fuzz_frag("[REDACTED:github_token]", None),
        fuzz_frag("token_url=https://example.invalid/oauth", None),
        fuzz_frag("https://[::1]:8080/@org/pkg", None),
        fuzz_frag("api_key = std::env::var(\"KEY\")", None),
        fuzz_frag(format!("password=\"{s1}\""), Some(s1.clone())),
        fuzz_frag(format!("password=\"{s1}"), Some(s1.clone())),
        fuzz_frag(format!("API密钥是{s2}"), Some(s2.clone())),
        fuzz_frag(format!("密码是“{s1}”"), Some(s1.clone())),
        fuzz_frag(format!("密码：\u{3000}{s2}"), Some(s2.clone())),
        fuzz_frag(format!("token=1,password=\"{s1}\""), Some(s1.clone())),
        fuzz_frag(
            format!("{{\\\"password\\\":\\\"{s2}\\\"}}"),
            Some(s2.clone()),
        ),
        fuzz_frag(format!("Authorization, \"{s1}\""), Some(s1.clone())),
        fuzz_frag(format!("Authorization: Bearer {s2}"), Some(s2.clone())),
        fuzz_frag(
            format!("Authorization: Digest username=\"u\",response=\"{digest}\""),
            Some(digest),
        ),
        fuzz_frag(format!("Bearer {s1}"), Some(s1.clone())),
        fuzz_frag(format!("Cookie: sid={gh}.{s1}"), Some(s1.clone())),
        fuzz_frag(format!("Set-Cookie: Path={s2}; Secure"), Some(s2.clone())),
        fuzz_frag(format!("curl -u dev:\"{s1}\""), Some(s1.clone())),
        fuzz_frag(format!("curl -u dev:{s2}\\ Q9"), Some(s2.clone())),
        fuzz_frag(format!("https://u:p://{s1}@host.invalid"), Some(s1.clone())),
        fuzz_frag(format!("https://{s2}@host.invalid/p"), Some(s2.clone())),
        fuzz_frag(format!("password=${{PWD:-{s1}}}"), Some(s1.clone())),
        fuzz_frag(format!("fix_{aws}"), Some(aws)),
        fuzz_frag(gh.clone(), Some(gh)),
        fuzz_frag(goog.clone(), Some(goog)),
        fuzz_frag(jwt.clone(), Some(jwt)),
        fuzz_frag(pem, Some(pem_body)),
    ];
    out.extend(build_d3_round5_fragments(&s1, &s2));
    out
}

fn build_d3_round5_fragments(s1: &str, s2: &str) -> Vec<FuzzFrag> {
    vec![
        fuzz_frag(format!("X-Api-Key: {s1}"), Some(s1.to_string())),
        fuzz_frag(format!("x-goog-api-key: {s2}"), Some(s2.to_string())),
        fuzz_frag(format!("API key: {s1}"), Some(s1.to_string())),
        fuzz_frag(format!("api.key={s2}"), Some(s2.to_string())),
        fuzz_frag(format!("--api-key {s1}"), Some(s1.to_string())),
        fuzz_frag(format!("**Password**: `{s2}`"), Some(s2.to_string())),
        fuzz_frag(format!("**Password:** {s1}"), Some(s1.to_string())),
        fuzz_frag(format!("**密码**：`{s2}`"), Some(s2.to_string())),
        fuzz_frag(format!("令牌(token)：{s1}"), Some(s1.to_string())),
        fuzz_frag(format!("密钥（测试用）：{s2}"), Some(s2.to_string())),
        fuzz_frag(format!("密码是：{s1}"), Some(s1.to_string())),
        fuzz_frag(format!("数据库密码为：{s2}"), Some(s2.to_string())),
        fuzz_frag(format!("密码就是{s1}"), Some(s1.to_string())),
        fuzz_frag(format!("我的 token 是 {s2}"), Some(s2.to_string())),
        fuzz_frag(format!("api key 为 {s1}"), Some(s1.to_string())),
        fuzz_frag(
            format!("curl https://x \\\n  -u dev:{s2}"),
            Some(s2.to_string()),
        ),
        fuzz_frag(format!("curl -su dev:{s1} https://x"), Some(s1.to_string())),
        fuzz_frag(
            format!("curl https://x --proxy-user dev:{s2}"),
            Some(s2.to_string()),
        ),
        fuzz_frag(format!("curl -U dev:{s1} https://x"), Some(s1.to_string())),
        fuzz_frag(format!("postgres://u:P@{s2}@h/db"), Some(s2.to_string())),
        fuzz_frag(
            format!("Authorization: Negotiate {s1}"),
            Some(s1.to_string()),
        ),
        fuzz_frag(
            format!("Authorization: AWS4-HMAC-SHA256 Credential=a/b, Signature={s2}"),
            Some(s2.to_string()),
        ),
        fuzz_frag(
            format!("let password: &str = \"{s1}\";"),
            Some(s1.to_string()),
        ),
        fuzz_frag(
            format!("password: &'static str = \"{s2}\""),
            Some(s2.to_string()),
        ),
        fuzz_frag("tokens: 1,234,567,890,123", None),
        fuzz_frag("api_key_env: ANTHROPIC_API_KEY_2", None),
        fuzz_frag("Authorization: required for all endpoints", None),
        fuzz_frag("token 是必填字段，长度 32 位", None),
        fuzz_frag("密码是必填项，长度至少 12 位", None),
        fuzz_frag("API key: 请联系管理员获取", None),
        fuzz_frag("http://localhost:8080/user@example.com", None),
        fuzz_frag("https://github.com/a/b@v1.2.3", None),
        fuzz_frag("ssh git@github.com:owner/repo.git", None),
        fuzz_frag("curl -s https://x -o a:b", None),
    ]
}

#[test]
fn d3_random_20000_redaction_idempotency_and_zero_leak() {
    let frags = build_d3_fuzz_fragments();
    let seps = [" ", "\n", " \u{000C} ", "\u{3000}", "\n\n", ";\n"];
    let mut seed: u64 = 0x5117_BED4_2000_0001;
    let mut next = || -> usize {
        seed ^= seed >> 12;
        seed ^= seed << 25;
        seed ^= seed >> 27;
        usize::try_from(seed.wrapping_mul(0x2545_F491_4F6C_DD1D)).unwrap_or(0)
    };

    let start = Instant::now();
    let mut total_planted: usize = 0;

    for case_idx in 0..20_000usize {
        let count = 1 + (next() % 6);
        let mut input = String::new();
        let mut planted: Vec<&str> = Vec::new();
        for i in 0..count {
            if i > 0 {
                // Unclosed quotes/Digest/multi-word unquoted Auth/curl lines run to EOL,
                // so separate them with `\n` to avoid merging unrelated lines into one header.
                let prev_needs_nl = input.ends_with("Q9")
                    || input.contains("Digest")
                    || input.contains("Negotiate")
                    || input.contains("AWS4-HMAC-SHA256")
                    || input.contains("password=\"Z3x7")
                    || input.ends_with("https://x");
                let sep = if prev_needs_nl {
                    "\n"
                } else {
                    seps[next() % seps.len()]
                };
                input.push_str(sep);
            }
            let frag = &frags[next() % frags.len()];
            input.push_str(&frag.text);
            if let Some(ref secret) = frag.planted_secret {
                planted.push(secret.as_str());
                total_planted += 1;
            }
        }

        let r1 = redact(&input).unwrap_or_else(|e| panic!("case {case_idx} failed: {e}"));
        let r2 = redact(&r1.text).unwrap_or_else(|e| panic!("case {case_idx} pass2 failed: {e}"));
        assert_eq!(
            r1.text, r2.text,
            "case {case_idx} non-idempotent: {input:?}"
        );
        assert_eq!(r2.redaction_count(), 0, "case {case_idx} re-redacted");
        for secret in planted {
            assert!(
                !r1.text.contains(secret),
                "case {case_idx} leaked {secret:?} in {:?} from {input:?}",
                r1.text
            );
        }
    }

    assert!(total_planted > 30_000);
    assert!(
        start.elapsed().as_secs_f64() < 60.0,
        "20k redaction fuzz exceeded timeout: {:?}",
        start.elapsed()
    );
}

// ============================================================================
// Round 5 regression tests (M1-110..M1-117) & D2 64 KiB prefix+sep matrix
// ============================================================================

fn assert_redacts_and_idempotent(cases: &[(&str, String, &str)]) {
    for (name, input, forbidden) in cases {
        let r1 = redact(input).unwrap();
        assert!(
            !r1.text.contains(forbidden),
            "case {name} leaked secret: {input:?} -> {:?}",
            r1.text
        );
        assert!(r1.redaction_count() >= 1, "case {name} had zero redactions");
        let r2 = redact(&r1.text).unwrap();
        assert_eq!(
            r2.text, r1.text,
            "case {name} not idempotent: {:?} -> {:?}",
            r1.text, r2.text
        );
        assert_eq!(r2.redaction_count(), 0, "case {name} re-redacted on pass 2");
    }
}

fn assert_keeps_unchanged(cases: &[(&str, &str)]) {
    for &(name, input) in cases {
        let res = redact(input).unwrap();
        assert_eq!(
            res.text, input,
            "false positive on {name}: {input:?} -> {:?}",
            res.text
        );
        assert_eq!(res.redaction_count(), 0, "unexpected count on {name}");
    }
}

#[test]
fn m1_110_key_connectors_redact_and_negative_controls() {
    let s = ["Zx9", "kQ2vLm8RtY4w"].concat();
    let leaks = [
        ("x_api_key", format!("X-Api-Key: {s}"), s.as_str()),
        ("x_goog_api_key", format!("x-goog-api-key: {s}"), s.as_str()),
        ("api_key_space", format!("API key: {s}"), s.as_str()),
        ("api_key_fw_colon", format!("API Key：{s}"), s.as_str()),
        ("access_key_dash", format!("access-key: {s}"), s.as_str()),
        ("access_key_space", format!("access key: {s}"), s.as_str()),
        ("private_key_dash", format!("private-key = {s}"), s.as_str()),
        ("private_key_space", format!("private key: {s}"), s.as_str()),
        ("api_dot_key", format!("api.key={s}"), s.as_str()),
        (
            "client_secret_dash",
            format!("client-secret: {s}"),
            s.as_str(),
        ),
        ("x_auth_token", format!("x-auth-token: {s}"), s.as_str()),
        ("cli_api_key_space", format!("--api-key {s}"), s.as_str()),
        ("cli_api_key_eq", format!("--api-key={s}"), s.as_str()),
        (
            "curl_x_api_key_multiline",
            format!("curl https://x \\\n  -H 'X-Api-Key: {s}'"),
            s.as_str(),
        ),
    ];
    assert_redacts_and_idempotent(&leaks);

    assert_keeps_unchanged(&[
        ("api_key_zh_prose", "API key: 请联系管理员获取"),
        ("x_api_key_url", "x-api-key-url: https://example.com/key"),
        ("api_key_env_dash", "api-key-env: ANTHROPIC_API_KEY_2"),
        (
            "private_key_path_dash",
            "private-key-path: ~/.ssh/id_ed25519",
        ),
        (
            "token_usage_prose",
            "token usage: 12,345 input / 67,890 output",
        ),
    ]);
}

#[test]
fn m1_111_markdown_emphasis_and_paren_notes_redact_and_controls() {
    let s = ["Zx9", "kQ2vLm8RtY4w"].concat();
    let star_pw = ["*aB3c", "D4eF5gH"].concat();
    let leaks = [
        ("md_bold_key", format!("**Password**: {s}"), s.as_str()),
        ("md_bold_key_bt", format!("**Password**: `{s}`"), s.as_str()),
        (
            "md_bold_colon_inside",
            format!("**Password:** {s}"),
            s.as_str(),
        ),
        ("md_bold_zh_bt", format!("**密码**：`{s}`"), s.as_str()),
        ("md_bold_zh_inside", format!("**密码：** {s}"), s.as_str()),
        ("md_bold_val", format!("Password: **{s}**"), s.as_str()),
        ("md_bold_val_bt", format!("Password: **`{s}`**"), s.as_str()),
        ("md_italic_star", format!("*token*: {s}"), s.as_str()),
        ("md_italic_under", format!("_token_: {s}"), s.as_str()),
        ("paren_ascii", format!("令牌(token)：{s}"), s.as_str()),
        ("paren_zh", format!("密钥（测试用）：{s}"), s.as_str()),
        ("paren_bold", format!("**密钥（测试用）**：{s}"), s.as_str()),
        (
            "paren_exact_20_chars",
            format!("密钥（12345678901234567890）：{s}"),
            s.as_str(),
        ),
        (
            "unclosed_leading_star_12char_pw",
            format!("password={star_pw}"),
            star_pw.as_str(),
        ),
    ];
    assert_redacts_and_idempotent(&leaks);

    // Symmetric bold value preserves surrounding `**`.
    assert_eq!(
        redact(&format!("Password: **{s}**")).unwrap().text,
        "Password: **[REDACTED:generic_secret]**"
    );

    // Revised §3.5 (Round 7): Layer 1's 20/21-char paren-note boundary is verified with a
    // non-random password (Layer 2 intentionally catches random-looking `s` regardless of note length).
    let non_random_pw = ["correcthorse", "battery"].concat();
    let note_20_non_rand = format!("密码（12345678901234567890）：{non_random_pw}");
    let note_21_non_rand = format!("密码（123456789012345678901）：{non_random_pw}");
    let note_nl_non_rand = format!("密码（跨行\n说明）：{non_random_pw}");
    let note_two_non_rand = format!("密码(a)(b)：{non_random_pw}");
    assert_redacts_and_idempotent(&[
        (
            "paren_20_non_rand",
            note_20_non_rand,
            non_random_pw.as_str(),
        ),
        (
            "paren_21_random_layer2",
            format!("密钥（123456789012345678901）：{s}"),
            s.as_str(),
        ),
        (
            "paren_two_random_layer2",
            format!("令牌(a)(b)：{s}"),
            s.as_str(),
        ),
    ]);
    assert_keeps_unchanged(&[
        ("md_bold_zh_prose", "**Password**: 请联系管理员获取"),
        ("paren_zh_prose", "密钥（测试用）：请在登录页输入"),
        ("paren_over_20_chars_non_rand", &note_21_non_rand),
        ("paren_cross_newline_non_rand", &note_nl_non_rand),
        ("paren_two_notes_non_rand", &note_two_non_rand),
        ("all_stars_placeholder", "password = ****************"),
    ]);
}

#[test]
fn m1_112_chinese_connecting_words_for_all_keys_and_controls() {
    let s = ["Zx9", "kQ2vLm8RtY4w"].concat();
    let leaks = [
        ("zh_shi_colon", format!("密码是：{s}"), s.as_str()),
        ("zh_wei_colon", format!("数据库密码为：{s}"), s.as_str()),
        ("zh_jiushi", format!("密码就是{s}"), s.as_str()),
        ("zh_jiushi_colon", format!("密码就是：{s}"), s.as_str()),
        ("en_key_shi", format!("我的 token 是 {s}"), s.as_str()),
        ("en_key_shi_tight", format!("token是{s}"), s.as_str()),
        ("en_space_key_wei", format!("api key 为 {s}"), s.as_str()),
        (
            "en_space_key_wei_colon",
            format!("api key 为：{s}"),
            s.as_str(),
        ),
        ("en_key_jiushi", format!("secret 就是 {s}"), s.as_str()),
    ];
    assert_redacts_and_idempotent(&leaks);

    assert_keeps_unchanged(&[
        ("token_shi_prose", "token 是必填字段，长度 32 位"),
        ("pw_shi_prose", "密码是必填项，长度至少 12 位"),
        ("token_wei_prose", "token 为纯文本配置说明"),
        ("pw_jiushi_prose", "密码就是默认占位符"),
        ("en_key_shi_no_digit", "我的 token 是 authentication"),
    ]);
}

#[test]
fn m1_113_curl_line_continuations_combined_flags_and_proxy_user() {
    let s = ["Zx9", "kQ2vLm8RtY4w"].concat();
    let leaks = [
        (
            "curl_cont_u",
            format!("curl https://x \\\n  -u dev:{s}"),
            s.as_str(),
        ),
        (
            "curl_cont_user_val",
            format!("curl --user \\\n dev:{s} x"),
            s.as_str(),
        ),
        (
            "curl_cont_multiline",
            format!("curl -X POST https://x \\\n --user \"dev:{s}\" \\\n -d a"),
            s.as_str(),
        ),
        (
            "curl_cont_crlf",
            format!("curl https://x \\\r\n  -u dev:{s}"),
            s.as_str(),
        ),
        (
            "curl_combined_su",
            format!("curl -su dev:{s} x"),
            s.as_str(),
        ),
        (
            "curl_combined_sSu",
            format!("curl -sSu dev:{s} x"),
            s.as_str(),
        ),
        (
            "curl_combined_su_attached",
            format!("curl -sudev:{s} x"),
            s.as_str(),
        ),
        (
            "curl_proxy_user",
            format!("curl https://a --proxy-user dev:{s}"),
            s.as_str(),
        ),
        (
            "curl_proxy_user_eq",
            format!("curl https://a --proxy-user=dev:{s}"),
            s.as_str(),
        ),
        (
            "curl_cap_u",
            format!("curl -U dev:{s} https://a"),
            s.as_str(),
        ),
        (
            "curl_combined_kU",
            format!("curl -kU dev:{s} https://a"),
            s.as_str(),
        ),
        (
            "curl_cap_u_attached",
            format!("curl -Udev:{s} https://a"),
            s.as_str(),
        ),
        (
            "curl_cont_inside_token",
            format!("curl -u dev:p1\\\n{s} https://x"),
            s.as_str(),
        ),
    ];
    assert_redacts_and_idempotent(&leaks);

    assert_keeps_unchanged(&[
        ("curl_output_colon", "curl -s https://x -o a:b"),
        ("curl_o_attached_u", "curl -ouser:pass12345678 https://x"),
        ("curl_xput_not_cap_u", "curl -XPUT https://x -d a:b"),
        ("curl_cap_u_no_colon", "curl -U proxy_user_only https://x"),
        (
            "curl_proxy_user_env",
            "curl --proxy-user admin:$PROXY_PASS https://x",
        ),
    ]);
}

#[test]
fn m1_114_url_password_with_unescaped_at_and_negative_controls() {
    let s = ["Zx9", "kQ2vLm8RtY4w"].concat();
    let leaks = [
        (
            "url_pw_single_at",
            format!("postgres://u:P@ss{s}@h/db"),
            s.as_str(),
        ),
        (
            "url_pw_pa_at",
            format!("postgres://u:pa@{s}@h/db"),
            s.as_str(),
        ),
        (
            "url_https_pw_at",
            format!("https://u:P@{s}@h/x"),
            s.as_str(),
        ),
        (
            "url_pw_leading_at",
            format!("postgres://u:@{s}@h/db"),
            s.as_str(),
        ),
        (
            "url_pw_multi_at",
            format!("postgres://u:p@1@{s}@h:5432/db"),
            s.as_str(),
        ),
    ];
    assert_redacts_and_idempotent(&leaks);

    // Path, query, and fragment `@` after the host must be preserved intact.
    assert_eq!(
        redact(&format!("postgres://u:{s}@h/path/user@example.com"))
            .unwrap()
            .text,
        "postgres://[REDACTED:url_credentials]@h/path/user@example.com"
    );
    assert_eq!(
        redact(&format!("postgres://u:{s}@h?email=a@b.com"))
            .unwrap()
            .text,
        "postgres://[REDACTED:url_credentials]@h?email=a@b.com"
    );
    assert_eq!(
        redact(&format!("postgres://u:{s}@h#ref@1")).unwrap().text,
        "postgres://[REDACTED:url_credentials]@h#ref@1"
    );

    assert_keeps_unchanged(&[
        (
            "localhost_port_email",
            "http://localhost:8080/user@example.com",
        ),
        ("github_pkg_version_at", "https://github.com/a/b@v1.2.3"),
        ("ssh_scp_command", "ssh git@github.com:owner/repo.git"),
        ("npm_scoped_registry", "http://localhost:4873/@scope/pkg"),
        ("ipv6_scoped_pkg", "https://[::1]:8080/@org/pkg"),
    ]);
}

#[test]
fn m1_115_other_auth_schemes_and_unschemed_prose_controls() {
    let s = ["Zx9", "kQ2vLm8RtY4w"].concat();
    let no_digit_single = ["AbCdEfGh", "IjKlMnOpQr"].concat();
    let leaks = [
        (
            "auth_negotiate",
            format!("Authorization: Negotiate {s}"),
            s.as_str(),
        ),
        (
            "proxy_auth_negotiate",
            format!("Proxy-Authorization: Negotiate {s}"),
            s.as_str(),
        ),
        (
            "auth_aws4_sig",
            format!("Authorization: AWS4-HMAC-SHA256 Credential=a/b, Signature={s}"),
            s.as_str(),
        ),
        (
            "json_auth_negotiate",
            format!("{{\"Authorization\": \"Negotiate {s}\"}}"),
            s.as_str(),
        ),
        (
            "json_auth_aws4",
            format!("{{\"Authorization\": \"AWS4-HMAC-SHA256 Credential=a/b, Signature={s}\"}}"),
            s.as_str(),
        ),
        (
            "curl_h_auth_aws4",
            format!("curl -H 'Authorization: AWS4-HMAC-SHA256 Credential=a/b, Signature={s}'"),
            s.as_str(),
        ),
        (
            "unschemed_single_no_digit",
            format!("Authorization: {no_digit_single}"),
            no_digit_single.as_str(),
        ),
    ];
    assert_redacts_and_idempotent(&leaks);

    assert_eq!(
        redact(&format!(
            "curl -H 'Authorization: AWS4-HMAC-SHA256 Credential=a/b, Signature={s}'"
        ))
        .unwrap()
        .text,
        "curl -H 'Authorization: [REDACTED:auth_header]'"
    );

    assert_keeps_unchanged(&[
        (
            "auth_prose_required",
            "Authorization: required for all endpoints",
        ),
        (
            "json_auth_prose",
            "{\"Authorization\": \"required for all endpoints\"}",
        ),
        ("auth_negotiate_prose", "Authorization: Negotiate required"),
        (
            "auth_negotiate_env",
            "Authorization: Negotiate ${KERBEROS_TOKEN}",
        ),
    ]);
}

#[test]
fn m1_116_rust_type_annotations_and_controls() {
    let s = ["Zx9", "kQ2vLm8RtY4w"].concat();
    let b64_eq = ["abcDEF", "123456=="].concat();
    let leaks = [
        (
            "rust_ref_str",
            format!("let password: &str = \"{s}\";"),
            s.as_str(),
        ),
        (
            "rust_static_str",
            format!("password: &'static str = \"{s}\""),
            s.as_str(),
        ),
        (
            "rust_option_ref_str",
            format!("const api_key: Option<&str> = Some(\"{s}\");"),
            s.as_str(),
        ),
        (
            "base64_eq_not_skipped_as_type",
            format!("password: {b64_eq}"),
            b64_eq.as_str(),
        ),
    ];
    assert_redacts_and_idempotent(&leaks);

    assert_keeps_unchanged(&[
        (
            "rust_fn_sig_ref_str",
            "fn verify(token: &str) -> Result<Claims, Error2>",
        ),
        ("rust_struct_field_static_str", "token: &'static str;"),
    ]);
}

#[test]
fn m1_117_non_password_alnum_upper_snake_and_env_var_suffixes() {
    let s = ["Zx9", "kQ2vLm8RtY4w"].concat();
    let upper_hex = ["A9F3B2C8", "E1D40765"].concat();
    let numeric_pw = ["12345678", "901234"].concat();

    assert_keeps_unchanged(&[
        ("tokens_comma_number", "tokens: 1,234,567,890,123"),
        ("token_digits_only", "token: 987654321098765"),
        ("api_key_env_upper", "api_key_env: ANTHROPIC_API_KEY_2"),
        ("api_key_var_upper", "api_key_var: MY_CUSTOM_VAR_1"),
        ("token_bare_upper_snake", "token: ANTHROPIC_API_KEY_2"),
        (
            "env_var_fn_arg_upper_snake",
            "api_key = std::env::var(\"ANTHROPIC_API_KEY_2\")",
        ),
        (
            "os_environ_subscript",
            "password = os.environ[\"DB_PASSWORD\"]",
        ),
        ("config_get_call", "password = config.get(\"db.password\")"),
        (
            "await_fetch_token",
            "const token = await fetchToken(userId, { refresh: true });",
        ),
        (
            "child_token_call",
            "token = cancellation_token.child_token()",
        ),
        ("pwd_fs_path", "pwd=/Users/dev/project/siltbed2"),
        ("upper_pwd_fs_path", "PWD=/Users/dev/work2024/app"),
        (
            "token_bucket_prose",
            "token bucket: capacity=100, refill=10",
        ),
        ("secretsmanager_action", "secretsmanager:GetSecretValue"),
        (
            "passwordless_sudo",
            "passwordless sudo setup: ubuntu22.04-server",
        ),
        (
            "session_token_budget",
            "session token budget: gemini-4-neon-xhigh",
        ),
        (
            "git_commit_sha",
            "commit 57902b0a8e4f1c2d3b4a5968778695a4b3c2d1e0",
        ),
        ("cookie_zh_prose", "Cookie: 用于保存登录状态"),
    ]);
    // `_env` and `_var` suffixes also exempt non-uppercase values.
    assert_keeps_unchanged(&[
        ("camel_env_suffix", &format!("apiKeyEnv: {s}")),
        ("camel_var_suffix", &format!("tokenVar: {s}")),
    ]);

    // Counter-examples that MUST still redact:
    let leaks = [
        (
            "numeric_password_still_redacts",
            format!("password: {numeric_pw}"),
            numeric_pw.as_str(),
        ),
        (
            "env_prefix_not_suffix",
            format!("env_secret: {s}"),
            s.as_str(),
        ),
        (
            "var_prefix_not_suffix",
            format!("var_token: {s}"),
            s.as_str(),
        ),
        (
            "upper_hex_no_underscore",
            format!("token: {upper_hex}"),
            upper_hex.as_str(),
        ),
        ("tokens_real_secret", format!("tokens: {s}"), s.as_str()),
    ];
    assert_redacts_and_idempotent(&leaks);
}

fn build_d2_redact_units() -> Vec<(String, String)> {
    const PREFIXES: &[(&str, &str)] = &[
        ("pem_begin", "-----BEGIN "),
        ("pem_pk", "-----BEGIN PRIVATE KEY-----"),
        ("anth", "sk-ant-"),
        ("oai", "sk-proj-"),
        ("aws", "AKIA"),
        ("gh", "ghp_"),
        ("gl", "glpat-"),
        ("goog", "AIza"),
        ("slack", "xoxb-"),
        ("stripe", "sk_live_"),
        ("npm", "npm_"),
        ("jwt", "eyJ"),
        ("jwt_dot", "eyJaaaaaaaaaa."),
        ("url_https", "https://"),
        ("url_pg", "postgres://u:"),
        ("auth", "Authorization"),
        ("pauth", "Proxy-Authorization"),
        ("bearer", "Bearer "),
        ("digest", "Authorization: Digest "),
        ("neg", "Authorization: Negotiate "),
        ("cookie", "Cookie"),
        ("setcookie", "Set-Cookie"),
        ("curl_u", "curl -u "),
        ("curl_su", "curl -su "),
        ("curl_pu", "curl --proxy-user "),
        ("curl_cont", "curl \\\n"),
        ("pw", "password"),
        ("pw_eq", "password="),
        ("apikey_dash", "api-key"),
        ("apikey_sp", "API key"),
        ("tok", "token"),
        ("tok_eq", "token="),
        ("zh_pw", "密码"),
        ("zh_key", "密钥"),
        ("md_pw", "**Password**"),
        ("cli_ak", "--api-key"),
        ("ph", "[REDACTED:"),
    ];
    const SEPS: &[(&str, &str)] = &[
        ("colon", ":"),
        ("fwcolon", "："),
        ("eq", "="),
        ("walrus", ":="),
        ("arrow", "=>"),
        ("comma", ","),
        ("semi", ";"),
        ("sp", " "),
        ("ff", "\u{000C}"),
        ("fwsp", "\u{3000}"),
        ("dq", "\""),
        ("bsq", "\\\""),
        ("bsnl", "\\\n"),
        ("shi", "是"),
        ("jiushi", "就是"),
        ("paren", "(x):"),
        ("mdstar", "** "),
        ("at", "@"),
        ("brace", "${"),
        ("cmdsub", "$( "),
        ("fncall", "f( "),
        ("under", "_"),
        ("dash", "-"),
    ];
    let mut units = Vec::with_capacity(PREFIXES.len() * SEPS.len());
    for &(pn, pt) in PREFIXES {
        for &(sn, st) in SEPS {
            units.push((format!("redact:{pn}+{sn}"), format!("{pt}{st}")));
        }
    }
    units
}

fn repeat_redact_unit_64kib(unit: &str) -> String {
    const TARGET_BYTES: usize = 64 * 1024;
    let reps = TARGET_BYTES.div_ceil(unit.len().max(1));
    let full = unit.repeat(reps);
    let cut = full.floor_char_boundary(TARGET_BYTES.min(full.len()));
    full[..cut].to_string()
}

#[test]
fn d2_redact_prefix_separator_64kib_matrix_with_timeout() {
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::Duration;
    let _perf_guard = crate::PERF_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    // Pre-initialize OnceLock compiled redactor so compilation time isn't charged to case 1.
    let _ = redact("warmup").unwrap();

    let jobs = build_d2_redact_units();
    let total_jobs = jobs.len();
    let workers = std::thread::available_parallelism()
        .map_or(4, std::num::NonZeroUsize::get)
        .min(8);
    let queue = Arc::new(Mutex::new(jobs));
    let active: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(vec![None; workers]));
    let (tx, rx) = mpsc::channel::<(String, Duration)>();

    for wid in 0..workers {
        let queue = Arc::clone(&queue);
        let active = Arc::clone(&active);
        let tx = tx.clone();
        std::thread::spawn(move || {
            loop {
                let job = queue.lock().ok().and_then(|mut q| q.pop());
                let Some((label, unit)) = job else {
                    break;
                };
                if let Ok(mut act) = active.lock() {
                    act[wid] = Some(label.clone());
                }
                let input = repeat_redact_unit_64kib(&unit);
                let t0 = Instant::now();
                let res =
                    redact(&input).unwrap_or_else(|e| panic!("D2 redact case {label} failed: {e}"));
                let elapsed = t0.elapsed();
                std::hint::black_box(&res.text);
                if let Ok(mut act) = active.lock() {
                    act[wid] = None;
                }
                if tx.send((label, elapsed)).is_err() {
                    break;
                }
            }
        });
    }
    drop(tx);

    let mut timings = Vec::with_capacity(total_jobs);
    for _ in 0..total_jobs {
        if let Ok((label, elapsed)) = rx.recv_timeout(Duration::from_secs(30)) {
            assert!(
                elapsed < Duration::from_secs(15),
                "D2 redact case {label} took {elapsed:?} (>= 15s)"
            );
            timings.push((label, elapsed));
        } else {
            let stuck = active.lock().map(|a| format!("{a:?}")).unwrap_or_default();
            panic!("D2 redact matrix timed out (> 30s); active workers: {stuck}");
        }
    }
    timings.sort_by_key(|a| std::cmp::Reverse(a.1));
    println!("D2 redact top 5 slowest ({total_jobs} cases):");
    for (label, dur) in timings.iter().take(5) {
        println!("  {label}: {:.2}ms", dur.as_secs_f64() * 1_000.0);
    }
}
