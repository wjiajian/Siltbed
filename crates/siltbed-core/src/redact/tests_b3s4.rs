//! Regression, false-positive, idempotency, and linearity tests for B3S4 vendor &
//! segmented secret token rules (`REDACTOR_VERSION == 12`).

use std::time::{Duration, Instant};

use super::*;

fn has_5byte_leak(out: &str, secret: &str) -> bool {
    if secret.len() < 5 {
        return out.contains(secret);
    }
    (0..=secret.len() - 5).any(|i| {
        secret
            .get(i..i + 5)
            .is_some_and(|slice| out.contains(slice))
    })
}

fn assert_redacted_in_contexts(label: &str, token: &str, expected_kind: RedactKind) {
    let placeholder = expected_kind.placeholder();
    // Contexts intentionally omit secret keywords (`api_key`, `secret`, `token`, etc.)
    // so every hit proves Layer 1 token rules caught it directly.
    let contexts: &[(&str, String, String)] = &[
        ("standalone", token.to_string(), placeholder.clone()),
        (
            "in_sentence",
            format!("use {token} for calls"),
            format!("use {placeholder} for calls"),
        ),
        (
            "double_quoted",
            format!("\"{token}\""),
            format!("\"{placeholder}\""),
        ),
        (
            "single_quoted",
            format!("'{token}'"),
            format!("'{placeholder}'"),
        ),
        (
            "backtick_quoted",
            format!("`{token}`"),
            format!("`{placeholder}`"),
        ),
        (
            "next_to_chinese",
            format!("当前配置是{token}请注意保管"),
            format!("当前配置是{placeholder}请注意保管"),
        ),
        (
            "line_start",
            format!("{token}\nsecond line"),
            format!("{placeholder}\nsecond line"),
        ),
        (
            "line_end",
            format!("first line\n{token}"),
            format!("first line\n{placeholder}"),
        ),
        (
            "url_param",
            format!("https://gw.test/v1?v={token}&m=1"),
            format!("https://gw.test/v1?v={placeholder}&m=1"),
        ),
        (
            "json_value",
            format!("{{\"v\":\"{token}\",\"n\":1}}"),
            format!("{{\"v\":\"{placeholder}\",\"n\":1}}"),
        ),
    ];

    for (ctx_name, input, expected_out) in contexts {
        let first =
            redact(input).unwrap_or_else(|e| panic!("[{label}/{ctx_name}] redact failed: {e}"));
        assert_eq!(
            first.text, *expected_out,
            "[{label}/{ctx_name}] unexpected redacted text"
        );
        assert_eq!(
            first.redaction_count(),
            1,
            "[{label}/{ctx_name}] expected exactly 1 redaction"
        );
        assert_eq!(
            first.offset_map.replacements()[0].kind,
            expected_kind,
            "[{label}/{ctx_name}] wrong RedactKind"
        );
        assert!(
            !has_5byte_leak(&first.text, token),
            "[{label}/{ctx_name}] leaked >=5-byte fragment of token into {:?}",
            first.text
        );
        assert_eq!(first.redactor_version, REDACTOR_VERSION);

        // Fixed-point idempotency: running a second pass must be a no-op.
        let second = redact(&first.text)
            .unwrap_or_else(|e| panic!("[{label}/{ctx_name}] second pass failed: {e}"));
        assert_eq!(
            second.text, first.text,
            "[{label}/{ctx_name}] non-idempotent output"
        );
        assert_eq!(
            second.redaction_count(),
            0,
            "[{label}/{ctx_name}] placeholder re-matched on second pass"
        );
    }
}

#[test]
fn redactor_version_bumped_to_12() {
    assert_eq!(REDACTOR_VERSION, 12);
    let res = redact("plain text").unwrap();
    assert_eq!(res.redactor_version, 12);
}

#[test]
fn b3s4_catches_segmented_sk_gateway_and_openrouter_keys() {
    let hex48 = [
        "9f3c8a1b4d7e",
        "2056c8f1a4b9",
        "e2d70538f6a1",
        "c4b9e2d70538",
    ]
    .concat();
    let hex64 = [
        "a1b2c3d4e5f60718",
        "293a4b5c6d7e8f90",
        "b2c3d4e5f6071829",
        "3a4b5c6d7e8f90a1",
    ]
    .concat();
    let rand16 = ["a9c4e7b2", "d1f8036a"].concat();

    let cases: &[(&str, String)] = &[
        (
            "gateway_single_name_with_key",
            ["sk-", "mygw-key-", &hex48].concat(),
        ),
        (
            "gateway_multi_segment_name_with_key",
            ["sk-", "acme-cn-prod-key-", &hex48].concat(),
        ),
        (
            "gateway_multi_segment_without_key",
            ["sk-", "acme-edge-gw-", &hex48].concat(),
        ),
        (
            "gateway_underscore_segments",
            ["sk-", "mygw_prod_key_", &hex48].concat(),
        ),
        (
            "sk_exact_16_random_middle_segment",
            ["sk-", "prox-", &rand16, "-v2"].concat(),
        ),
        ("openrouter_v1_64hex", ["sk-", "or-v1-", &hex64].concat()),
    ];

    for (label, tok) in cases {
        assert_redacted_in_contexts(label, tok, RedactKind::OpenAiKey);
    }
}

#[test]
fn b3s4_catches_non_sk_named_key_tokens() {
    let hex32 = ["9f3c8a1b4d7e2056", "c8f1a4b9e2d70538"].concat();
    let hex48 = [
        "9f3c8a1b4d7e",
        "2056c8f1a4b9",
        "e2d70538f6a1",
        "c4b9e2d70538",
    ]
    .concat();

    let cases: &[(&str, String)] = &[
        ("named_hyphen_32", ["mygw", "-key-", &hex32].concat()),
        (
            "named_multi_hyphen_48",
            ["acme-cn-gw", "-key-", &hex48].concat(),
        ),
        ("named_underscore_32", ["mygw", "_key_", &hex32].concat()),
        (
            "named_multi_underscore_48",
            ["acme_cn_gw", "_key_", &hex48].concat(),
        ),
        ("named_uppercase_key", ["ACME_GW", "_KEY_", &hex48].concat()),
    ];

    for (label, tok) in cases {
        assert_redacted_in_contexts(label, tok, RedactKind::GenericSecret);
    }
}

#[test]
fn b3s4_catches_common_service_fixed_prefix_tokens() {
    let alnum30 = ["AbCdEfGhIj", "KlMnOpQrSt", "UvWxYz0123"].concat();
    let alnum34 = ["AbCdEfGhIjKl", "MnOpQrStUvWx", "YzAbCdEfGh12"].concat();
    let alnum40 = ["AbCdEfGhIj", "KlMnOpQrSt", "UvWxYz0123", "456789aBcD"].concat();
    let alnum48 = [
        "9f3c8a1b4d7e",
        "2056c8f1a4b9",
        "e2d70538f6a1",
        "c4b9e2d70538",
    ]
    .concat();
    let alnum20 = ["AbCdEfGhIj", "0123456789"].concat();
    let hex64_lower = [
        "0123456789abcdef",
        "fedcba9876543210",
        "a1b2c3d4e5f60718",
        "293a4b5c6d7e8f90",
    ]
    .concat();
    let hex64_upper = hex64_lower.to_ascii_uppercase();
    let uuid_lower = ["550e8400-", "e29b-41d4-", "a716-446655440000"].concat();
    let uuid_upper = uuid_lower.to_ascii_uppercase();

    let cases: &[(&str, String)] = &[
        ("huggingface_30", ["hf_", &alnum30].concat()),
        ("huggingface_34", ["hf_", &alnum34].concat()),
        ("groq_40", ["gsk_", &alnum40].concat()),
        ("groq_48", ["gsk_", &alnum48].concat()),
        ("xai_40", ["xai-", &alnum40].concat()),
        ("xai_48", ["xai-", &alnum48].concat()),
        ("replicate_30", ["r8_", &alnum30].concat()),
        ("replicate_34", ["r8_", &alnum34].concat()),
        ("perplexity_40", ["pplx-", &alnum40].concat()),
        ("perplexity_48", ["pplx-", &alnum48].concat()),
        ("tavily_plain_20", ["tvly-", &alnum20].concat()),
        ("tavily_dev_30", ["tvly-", "dev-", &alnum30].concat()),
        ("tavily_prod_30", ["tvly-", "prod-", &alnum30].concat()),
        ("digitalocean_lower", ["dop_", "v1_", &hex64_lower].concat()),
        ("digitalocean_upper", ["dop_", "v1_", &hex64_upper].concat()),
        ("modelscope_lower", ["ms-", &uuid_lower].concat()),
        ("modelscope_upper", ["ms-", &uuid_upper].concat()),
    ];

    for (label, tok) in cases {
        assert_redacted_in_contexts(label, tok, RedactKind::GenericSecret);
    }
}

fn assert_unchanged_cases(cases: &[(&str, String)]) {
    for (label, input) in cases {
        let res = redact(input).unwrap_or_else(|e| panic!("[{label}] redact failed: {e}"));
        assert_eq!(
            res.text, *input,
            "[{label}] false positive redacted safe input: {input:?} -> {:?}",
            res.text
        );
        assert_eq!(res.redaction_count(), 0, "[{label}] unexpected redaction");
    }
}

#[test]
fn b3s4_does_not_false_positive_on_safe_identifiers() {
    let hex64 = [
        "a1b2c3d4e5f60718",
        "293a4b5c6d7e8f90",
        "b2c3d4e5f6071829",
        "3a4b5c6d7e8f90a1",
    ]
    .concat();
    let uuid = ["550e8400-", "e29b-41d4-", "a716-446655440000"].concat();

    let safe_inputs: Vec<(&str, String)> = vec![
        (
            "sklearn_package",
            "sk-learn-contrib-extension-name".to_string(),
        ),
        (
            "task_mgmt_key_features",
            "task-management-key-features".to_string(),
        ),
        (
            "risk_key_indicators",
            "risk-key-indicators-2024".to_string(),
        ),
        ("css_sk_circle", "sk-circle-fade-dot-12".to_string()),
        ("css_sk_cube", "sk-cube-grid".to_string()),
        (
            "primary_key_constraint",
            "primary-key-constraint-name-2024-01".to_string(),
        ),
        ("msg_id", "msg_01XFDUDYJgAACzvnptvVoYEL".to_string()),
        ("toolu_id", "toolu_01A09q90qw90lq917835lq9".to_string()),
        ("call_id", "call_abc123def456ghi78901234".to_string()),
        (
            "git_sha1",
            "commit a3f1c8e2b4d907165432fedcba9876543210abcd merged".to_string(),
        ),
        ("git_sha256", format!("sha256 {hex64}")),
        ("bare_uuid", uuid.clone()),
        ("id_uuid", format!("req-{uuid}")),
        ("named_key_uuid", format!("my-key-{uuid}")),
        ("items_uuid_left_boundary", format!("items-{uuid}")),
        ("params_uuid_left_boundary", format!("params-{uuid}")),
        (
            "xai_hyphenated_prose",
            "xai-explainable-artificial-intelligence-framework-docs".to_string(),
        ),
    ];

    assert_unchanged_cases(&safe_inputs);

    // Known placeholders must never be re-matched.
    for kind in RedactKind::ALL {
        let ph = kind.placeholder();
        let res = redact(&ph).unwrap();
        assert_eq!(res.text, ph);
        assert_eq!(res.redaction_count(), 0);
    }
}

#[test]
fn b3s4_does_not_false_positive_on_threshold_and_boundary_guards() {
    let hex48 = [
        "9f3c8a1b4d7e",
        "2056c8f1a4b9",
        "e2d70538f6a1",
        "c4b9e2d70538",
    ]
    .concat();
    let hex64 = [
        "a1b2c3d4e5f60718",
        "293a4b5c6d7e8f90",
        "b2c3d4e5f6071829",
        "3a4b5c6d7e8f90a1",
    ]
    .concat();

    let safe_inputs: Vec<(&str, String)> = vec![
        ("sk_15_chars_too_short", "sk-gw-a9c4e7b2d1f8036".to_string()),
        ("sk_alpha_only_20", "sk-gw-internationalization".to_string()),
        (
            "sk_digits_only_20",
            "sk-gw-20261226083928001234".to_string(),
        ),
        ("sk_only_1_switch", "sk-gw-abcdef0123456789".to_string()),
        ("sk_only_2_switches", "sk-gw-abc0123456789def".to_string()),
        (
            "sk_low_entropy_repeat",
            "sk-gw-a1a1a1a1a1a1a1a1".to_string(),
        ),
        (
            "sk_left_boundary_alnum",
            ["ask-", "or-v1-", &hex64].concat(),
        ),
        (
            "named_key_31_chars_too_short",
            ["mygw-key-", "9f3c8a1b4d7e2056c8f1a4b9e2d7053"].concat(),
        ),
        ("key_without_name_prefix", ["key-", &hex48].concat()),
        ("leading_dash_key_without_name", ["-key-", &hex48].concat()),
        (
            "named_key_low_entropy",
            "mygw-key-a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1".to_string(),
        ),
        ("hf_29_chars", ["hf_", &"a".repeat(29)].concat()),
        ("gsk_39_chars", ["gsk_", &"a".repeat(39)].concat()),
        ("xai_39_chars", ["xai-", &"a".repeat(39)].concat()),
        ("r8_29_chars", ["r8_", &"a".repeat(29)].concat()),
        ("pplx_39_chars", ["pplx-", &"a".repeat(39)].concat()),
        ("tvly_19_chars", ["tvly-", &"a".repeat(19)].concat()),
        ("tvly_dev_19_chars", ["tvly-dev-", &"a".repeat(19)].concat()),
        ("dop_v1_63_hex", ["dop_v1_", &"a".repeat(63)].concat()),
        ("dop_v1_non_hex", ["dop_v1_", &"g".repeat(64)].concat()),
        (
            "ms_malformed_uuid",
            "ms-550e8400-e29b-41d4-a716-44665544000".to_string(),
        ),
        ("left_alnum_hf", ["xhf_", &"a".repeat(34)].concat()),
        ("left_alnum_gsk", ["xgsk_", &"a".repeat(44)].concat()),
        ("left_alnum_xai", ["xxai-", &"a".repeat(44)].concat()),
        ("left_alnum_r8", ["xr8_", &"a".repeat(34)].concat()),
        ("left_alnum_pplx", ["xpplx-", &"a".repeat(44)].concat()),
        ("left_alnum_tvly", ["xtvly-", &"a".repeat(24)].concat()),
        ("left_alnum_dop", ["xdop_v1_", &hex64].concat()),
    ];

    assert_unchanged_cases(&safe_inputs);
}

#[test]
fn b3s4_existing_vendor_kinds_unchanged() {
    let hex48 = [
        "9f3c8a1b4d7e",
        "2056c8f1a4b9",
        "e2d70538f6a1",
        "c4b9e2d70538",
    ]
    .concat();

    let vendor_cases: Vec<(RedactKind, String)> = vec![
        (
            RedactKind::AnthropicKey,
            ["sk-ant-", "api03-", "AbCdEfGhIjKlMnOpQrStUvWxYz012345"].concat(),
        ),
        (
            RedactKind::AnthropicKey,
            ["sk-ant-", "sid01-", &hex48].concat(),
        ),
        (
            RedactKind::AnthropicKey,
            ["sk-ant-", "key-", &hex48].concat(),
        ),
        (
            RedactKind::OpenAiKey,
            ["sk-proj-", "aBcDeFgHiJkLmNoPqRsTuVwXyZ012345"].concat(),
        ),
        (
            RedactKind::OpenAiKey,
            ["sk-svcacct-", "aBcDeFgHiJkLmNoPqRsTuVwXyZ012345"].concat(),
        ),
        (
            RedactKind::OpenAiKey,
            ["sk-admin-", "aBcDeFgHiJkLmNoPqRsTuVwXyZ012345"].concat(),
        ),
        (
            RedactKind::OpenAiKey,
            [
                "sk-",
                "abcdefghijklmnopqrst",
                "T3BlbkFJ",
                "uvwxyz0123456789abcd",
            ]
            .concat(),
        ),
        (
            RedactKind::OpenAiKey,
            ["sk-", "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"].concat(),
        ),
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
    ];

    for (expected_kind, sample) in vendor_cases {
        let input = format!("前文 {sample} 后文");
        let res = redact(&input).unwrap();
        assert_eq!(
            res.text,
            format!("前文 {} 后文", expected_kind.placeholder()),
            "vendor kind changed for {expected_kind:?}"
        );
        assert_eq!(res.redaction_count(), 1);
        assert_eq!(res.offset_map.replacements()[0].kind, expected_kind);
    }
}

fn repeat_to_64kib(unit: &str) -> String {
    const TARGET_BYTES: usize = 64 * 1024;
    let reps = TARGET_BYTES.div_ceil(unit.len().max(1));
    let full = unit.repeat(reps);
    let cut = full.floor_char_boundary(TARGET_BYTES.min(full.len()));
    full[..cut].to_string()
}

#[test]
fn b3s4_adversarial_64kib_inputs_remain_linear() {
    let _perf_guard = crate::PERF_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    // Warm up compiled redactor once so regex compile cost is excluded.
    let _ = redact("warmup").unwrap();

    let adversarial_units: &[(&str, &str)] = &[
        ("sk_a_repeat", "sk-a-"),
        ("sk_ant_repeat", "sk-ant-"),
        ("ask_sk_repeat", "ask-sk-a-"),
        ("key_dash_repeat", "-key-"),
        ("key_underscore_repeat", "_key_"),
        ("all_hyphens", "-"),
        ("all_underscores", "_"),
        ("mixed_hyphens_underscores", "-_"),
        ("sk_low_entropy_16", "sk-a1a1a1a1a1a1a1a1-"),
        (
            "named_key_low_entropy_32",
            "a-key-a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1-",
        ),
    ];

    for (label, unit) in adversarial_units {
        let input = repeat_to_64kib(unit);
        let t0 = Instant::now();
        let res = redact(&input).unwrap_or_else(|e| panic!("[{label}] redact failed: {e}"));
        let elapsed = t0.elapsed();
        std::hint::black_box(&res.text);
        assert!(
            elapsed < Duration::from_secs(5),
            "adversarial 64 KiB case {label:?} took {elapsed:?} (non-linear)"
        );
    }
}
