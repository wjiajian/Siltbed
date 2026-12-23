//! Vendor API token rules (bounded regex + linear right extension) and
//! unbounded-length linear JWT scanner (§3.5, M1-84).

use regex::{Regex, RegexBuilder};

use crate::redact::primitives::{ByteMatch, ensure_progress, is_exact_known_placeholder};
use crate::redact::{RedactError, RedactKind};

#[derive(Debug, Clone, Copy)]
enum RightExtension {
    Alnum,
    AlnumUnderscore,
    AlnumHyphen,
    AlnumUnderscoreHyphen,
}

impl RightExtension {
    const fn allows(self, b: u8) -> bool {
        match self {
            Self::Alnum => b.is_ascii_alphanumeric(),
            Self::AlnumUnderscore => b.is_ascii_alphanumeric() || b == b'_',
            Self::AlnumHyphen => b.is_ascii_alphanumeric() || b == b'-',
            Self::AlnumUnderscoreHyphen => b.is_ascii_alphanumeric() || b == b'_' || b == b'-',
        }
    }
}

struct VendorRuleSpec {
    name: &'static str,
    kind: RedactKind,
    pattern: &'static str,
    extension: RightExtension,
}

/// Vendor token patterns enforce left boundary `^|[^A-Za-z0-9]` (catching `fix_AKIA...`),
/// omit right `\b` (catching Google keys ending in `-`), use strictly bounded quantifiers,
/// and linearly extend right across their exact token charset (§3.5).
const VENDOR_RULE_SPECS: &[VendorRuleSpec] = &[
    VendorRuleSpec {
        name: "anthropic_key",
        kind: RedactKind::AnthropicKey,
        pattern: r"(?:^|[^A-Za-z0-9])(sk-ant-(?:(?:api\d{2}|admin\d{2}|sid\d{2})-)?[A-Za-z0-9_\-]{20,256})",
        extension: RightExtension::AlnumUnderscoreHyphen,
    },
    VendorRuleSpec {
        name: "openai_key",
        kind: RedactKind::OpenAiKey,
        pattern: r"(?:^|[^A-Za-z0-9])(sk-(?:(?:proj|svcacct|admin)-[A-Za-z0-9_\-]{20,256}|[A-Za-z0-9]{20,64}T3BlbkFJ[A-Za-z0-9]{20,256}|[A-Za-z0-9]{32,256}))",
        extension: RightExtension::AlnumUnderscoreHyphen,
    },
    VendorRuleSpec {
        name: "aws_access_key",
        kind: RedactKind::AwsAccessKey,
        pattern: r"(?:^|[^A-Za-z0-9])((?:AKIA|ASIA|ABIA|ACCA)[0-9A-Z]{16})",
        extension: RightExtension::Alnum,
    },
    VendorRuleSpec {
        name: "github_token",
        kind: RedactKind::GitHubToken,
        pattern: r"(?:^|[^A-Za-z0-9])((?:(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{36,255}|github_pat_[A-Za-z0-9_]{22,255}))",
        extension: RightExtension::AlnumUnderscore,
    },
    VendorRuleSpec {
        name: "gitlab_token",
        kind: RedactKind::GitLabToken,
        pattern: r"(?:^|[^A-Za-z0-9])(gl(?:pat|dt|rt|soat|cbt)-[A-Za-z0-9_\-]{20,256})",
        extension: RightExtension::AlnumUnderscoreHyphen,
    },
    VendorRuleSpec {
        name: "google_api_key",
        kind: RedactKind::GoogleApiKey,
        pattern: r"(?:^|[^A-Za-z0-9])(AIza[0-9A-Za-z_\-]{35})",
        extension: RightExtension::AlnumUnderscoreHyphen,
    },
    VendorRuleSpec {
        name: "slack_token",
        kind: RedactKind::SlackToken,
        pattern: r"(?:^|[^A-Za-z0-9])((?:xox[baprs]-[0-9A-Za-z\-]{10,256}|xapp-\d-[A-Z0-9]{1,32}-\d{1,32}-[A-Za-z0-9]{1,256}|https://hooks\.slack\.com/services/T[A-Z0-9]{8,32}/B[A-Z0-9]{8,32}/[A-Za-z0-9]{16,256}))",
        extension: RightExtension::AlnumHyphen,
    },
    VendorRuleSpec {
        name: "stripe_key",
        kind: RedactKind::StripeKey,
        pattern: r"(?:^|[^A-Za-z0-9])((?:(?:sk|rk)_(?:live|test)_[0-9A-Za-z]{20,256}|whsec_[0-9A-Za-z]{20,256}))",
        extension: RightExtension::Alnum,
    },
    VendorRuleSpec {
        name: "npm_token",
        kind: RedactKind::NpmToken,
        pattern: r"(?:^|[^A-Za-z0-9])(npm_[A-Za-z0-9]{36})",
        extension: RightExtension::Alnum,
    },
];

pub(crate) struct CompiledVendorRule {
    kind: RedactKind,
    regex: Regex,
    extension: RightExtension,
}

pub(crate) fn compile_vendor_rules(
    size_limit: usize,
    dfa_size_limit: usize,
) -> Result<Vec<CompiledVendorRule>, RedactError> {
    let mut rules = Vec::with_capacity(VENDOR_RULE_SPECS.len());
    for spec in VENDOR_RULE_SPECS {
        let regex = RegexBuilder::new(spec.pattern)
            .size_limit(size_limit)
            .dfa_size_limit(dfa_size_limit)
            .build()
            .map_err(|_| RedactError::RuleCompileFailed { rule: spec.name })?;
        rules.push(CompiledVendorRule {
            kind: spec.kind,
            regex,
            extension: spec.extension,
        });
    }
    Ok(rules)
}

pub(crate) fn scan_vendor_tokens(
    rules: &[CompiledVendorRule],
    text: &str,
    out: &mut Vec<ByteMatch>,
) {
    let bytes = text.as_bytes();
    for rule in rules {
        let mut search_from: usize = 0;
        while search_from < text.len() {
            let Some(caps) = rule.regex.captures_at(text, search_from) else {
                break;
            };
            let Some(m) = caps.get(1) else {
                break;
            };

            let start = m.start();
            let mut end = m.end();
            while let Some(&b) = bytes.get(end) {
                if rule.extension.allows(b) {
                    end += 1;
                } else {
                    break;
                }
            }

            if let Some(matched) = text.get(start..end)
                && !is_exact_known_placeholder(matched)
            {
                out.push(ByteMatch {
                    start,
                    end,
                    kind: rule.kind,
                });
            }

            search_from = ensure_progress(text, search_from, end);
        }
    }
}

const fn is_base64url_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

/// Strictly linear JWT scanner per revised §3.5 (M1-84, M1-144):
///
/// Matches `eyJ<seg1>.<seg2>.<seg3>` at left boundary `^|[^A-Za-z0-9]` where:
/// - `seg1` starts with `eyJ` and has total length >= 10,
/// - `seg2` and `seg3` are non-empty `Base64URL` runs of any length (`e30` = `{}` is valid).
pub(crate) fn scan_jwts(text: &str, out: &mut Vec<ByteMatch>) {
    const PREFIX: &str = "eyJ";
    let bytes = text.as_bytes();
    let mut cursor: usize = 0;

    while let Some(tail) = text.get(cursor..) {
        let Some(rel) = tail.find(PREFIX) else {
            break;
        };
        let start = cursor + rel;
        if start > 0 && bytes.get(start - 1).is_some_and(u8::is_ascii_alphanumeric) {
            cursor = start + PREFIX.len();
            continue;
        }

        let mut p = start + PREFIX.len();
        while bytes.get(p).is_some_and(|&b| is_base64url_byte(b)) {
            p += 1;
        }
        let seg1_len = p - start;
        if bytes.get(p) != Some(&b'.') {
            cursor = ensure_progress(text, start, p);
            continue;
        }
        if seg1_len < 10 {
            cursor = ensure_progress(text, start, p + 1);
            continue;
        }

        let seg2_start = p + 1;
        p = seg2_start;
        while bytes.get(p).is_some_and(|&b| is_base64url_byte(b)) {
            p += 1;
        }
        let seg2_len = p - seg2_start;
        if bytes.get(p) != Some(&b'.') {
            cursor = ensure_progress(text, start, p);
            continue;
        }
        if seg2_len == 0 {
            cursor = ensure_progress(text, start, p + 1);
            continue;
        }

        let seg3_start = p + 1;
        p = seg3_start;
        while bytes.get(p).is_some_and(|&b| is_base64url_byte(b)) {
            p += 1;
        }
        if p == seg3_start {
            cursor = ensure_progress(text, start, p);
            continue;
        }

        out.push(ByteMatch {
            start,
            end: p,
            kind: RedactKind::Jwt,
        });
        cursor = ensure_progress(text, start, p);
    }
}
