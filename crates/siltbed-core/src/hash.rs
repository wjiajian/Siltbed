//! Canonical length-prefixed SHA-256 hashing for Siltbed domain entities.
//!
//! Every variable-length field is encoded with an explicit 8-byte little-endian
//! byte length prefix, and every optional field carries a 1-byte presence tag
//! (`0` for `None`, `1` for `Some`) so distinct field boundaries or `None` vs
//! `Some("")` can never collide.

use std::collections::BTreeSet;

use sha2::{Digest, Sha256};

use crate::model::{AuthorKind, Category, Lifecycle, QuotedSpan, RefKind, Scope, Stance};

const DOMAIN_CONTENT_HASH: &str = "siltbed:content_hash:v1";
const DOMAIN_DEDUPE_HASH: &str = "siltbed:dedupe_hash:v1";
const DOMAIN_IDEMPOTENCY_KEY: &str = "siltbed:idempotency_key:v1";
const DOMAIN_IDEMPOTENCY_REQ: &str = "siltbed:idempotency_req:v1";
const DOMAIN_EVIDENCE_STAMP: &str = "siltbed:evidence_stamp:v1";
const DOMAIN_EVIDENCE_STAMP_ALL: &str = "siltbed:evidence_stamp_all:v1";
const DOMAIN_EVIDENCE_STAMP_SET: &str = "siltbed:evidence_stamp_set:v1";
const DOMAIN_TOMBSTONE_SESSION: &str = "siltbed:tombstone:session:v1";
const DOMAIN_TOMBSTONE_EVENT: &str = "siltbed:tombstone:event:v1";
const DOMAIN_TOMBSTONE_MEMORY_ID: &str = "siltbed:tombstone:memory_id:v1";
const DOMAIN_TOMBSTONE_MEMORY_DEDUPE: &str = "siltbed:tombstone:memory_dedupe:v1";
const DOMAIN_IMPORT_LOCATOR: &str = "siltbed:import:locator:v1";
const DOMAIN_IMPORT_CONTENT: &str = "siltbed:import:content:v1";

const SHA256_BLOCK_SIZE: usize = 64;

#[cfg(test)]
std::thread_local! {
    static HASH_BYTE_UPDATES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn take_hash_byte_updates() -> usize {
    HASH_BYTE_UPDATES.with(|c| c.replace(0))
}

#[cfg(test)]
fn record_hash_byte_update() {
    HASH_BYTE_UPDATES.with(|c| c.set(c.get().saturating_add(1)));
}

/// Streaming canonical length-prefixed SHA-256 hasher.
#[derive(Debug, Clone)]
pub struct CanonicalHasher {
    hasher: Sha256,
}

impl CanonicalHasher {
    /// Start a new hasher with an explicit domain separation tag.
    pub fn new(domain: &str) -> Self {
        let mut h = Self {
            hasher: Sha256::new(),
        };
        h.write_len_prefixed(domain.as_bytes());
        h
    }

    fn write_len_prefixed(&mut self, bytes: &[u8]) {
        let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        self.hasher.update(len.to_le_bytes());
        self.hasher.update(bytes);
    }

    pub fn update_bytes(&mut self, bytes: &[u8]) {
        #[cfg(test)]
        record_hash_byte_update();
        self.write_len_prefixed(bytes);
    }

    pub fn update_str(&mut self, s: &str) {
        self.update_bytes(s.as_bytes());
    }

    pub fn update_opt_str(&mut self, opt: Option<&str>) {
        match opt {
            None => self.hasher.update([0u8]),
            Some(s) => {
                self.hasher.update([1u8]);
                self.update_str(s);
            }
        }
    }

    pub fn update_i64(&mut self, value: i64) {
        self.hasher.update(value.to_le_bytes());
    }

    pub fn update_opt_i64(&mut self, opt: Option<i64>) {
        match opt {
            None => self.hasher.update([0u8]),
            Some(v) => {
                self.hasher.update([1u8]);
                self.update_i64(v);
            }
        }
    }

    pub fn update_u64(&mut self, value: u64) {
        self.hasher.update(value.to_le_bytes());
    }

    pub fn update_bool(&mut self, value: bool) {
        self.hasher.update([u8::from(value)]);
    }

    pub fn update_f64(&mut self, value: f64) {
        // Normalize -0.0 to +0.0 so semantically equal floats hash identically.
        let normalized = if value == 0.0 { 0.0_f64 } else { value };
        self.hasher.update(normalized.to_bits().to_le_bytes());
    }

    pub fn update_list_len(&mut self, len: usize) {
        let len_u64 = u64::try_from(len).unwrap_or(u64::MAX);
        self.update_u64(len_u64);
    }

    pub fn update_sorted_refs(&mut self, refs: &[(RefKind, String)]) {
        let unique: BTreeSet<(&'static str, &str)> =
            refs.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        self.update_list_len(unique.len());
        for (kind, value) in unique {
            self.update_str(kind);
            self.update_str(value);
        }
    }

    pub fn finalize(self) -> [u8; 32] {
        self.hasher.finalize().into()
    }
}

/// Inputs to `content_hash` per §3.3 (`category, stance, title, body, valid_from, valid_to, expires_at`).
#[derive(Debug, Clone, Copy)]
pub struct ContentHashInput<'a> {
    pub category: Category,
    pub stance: Stance,
    pub title: &'a str,
    pub body: &'a str,
    pub valid_from: Option<i64>,
    pub valid_to: Option<i64>,
    pub expires_at: Option<i64>,
}

/// Compute `content_hash = SHA-256(LP(category, stance, title, body, valid_from, valid_to, expires_at))`.
pub fn content_hash(input: &ContentHashInput<'_>) -> [u8; 32] {
    let mut h = CanonicalHasher::new(DOMAIN_CONTENT_HASH);
    h.update_str(input.category.as_str());
    h.update_str(input.stance.as_str());
    h.update_str(input.title);
    h.update_str(input.body);
    h.update_opt_i64(input.valid_from);
    h.update_opt_i64(input.valid_to);
    h.update_opt_i64(input.expires_at);
    h.finalize()
}

/// Inputs to `dedupe_hash` per revised §3.3.
#[derive(Debug, Clone, Copy)]
pub struct DedupeHashInput<'a> {
    pub provider: Option<&'a str>,
    pub native_session_id: Option<&'a str>,
    pub scope: Scope,
    pub project_id: Option<&'a str>,
    pub topic_key: Option<&'a str>,
    pub memory_id: Option<&'a str>,
    pub base_version_id: Option<&'a str>,
    pub supersedes_memory_id: Option<&'a str>,
    pub origin_project_id: Option<&'a str>,
    pub category: Category,
    pub stance: Stance,
    pub lifecycle: Lifecycle,
    pub title: &'a str,
    pub body: &'a str,
    pub quote: Option<&'a str>,
    pub refs: &'a [(RefKind, String)],
    pub valid_from: Option<i64>,
    pub valid_to: Option<i64>,
    /// Caller-requested `expires_at` (before default handoff TTL expansion).
    pub requested_expires_at: Option<i64>,
}

/// Compute `dedupe_hash` per revised §3.3 with length-prefixed canonical encoding.
pub fn dedupe_hash(input: &DedupeHashInput<'_>) -> [u8; 32] {
    let mut h = CanonicalHasher::new(DOMAIN_DEDUPE_HASH);
    h.update_opt_str(input.provider);
    h.update_opt_str(input.native_session_id);
    h.update_str(input.scope.as_str());
    h.update_opt_str(input.project_id);
    h.update_opt_str(input.topic_key);
    h.update_opt_str(input.memory_id);
    h.update_opt_str(input.base_version_id);
    h.update_opt_str(input.supersedes_memory_id);
    h.update_opt_str(input.origin_project_id);
    h.update_str(input.category.as_str());
    h.update_str(input.stance.as_str());
    h.update_str(input.lifecycle.as_str());
    h.update_str(input.title);
    h.update_str(input.body);
    h.update_opt_str(input.quote);
    h.update_sorted_refs(input.refs);
    h.update_opt_i64(input.valid_from);
    h.update_opt_i64(input.valid_to);
    h.update_opt_i64(input.requested_expires_at);
    h.finalize()
}

/// Hash a caller-supplied `idempotency_key` so raw keys are never stored in `store.db`.
pub fn idempotency_key_hash(key: &str) -> [u8; 32] {
    let mut h = CanonicalHasher::new(DOMAIN_IDEMPOTENCY_KEY);
    h.update_str(key);
    h.finalize()
}

/// Canonical fields of a `remember` request for `idempotency_keys.request_hash`.
#[derive(Debug, Clone, Copy)]
pub struct IdempotencyRequestInput<'a> {
    pub actor: &'a str,
    pub scope: Scope,
    pub project_id: Option<&'a str>,
    pub origin_project_id: Option<&'a str>,
    pub lifecycle: Lifecycle,
    pub topic_key: Option<&'a str>,
    pub memory_id: Option<&'a str>,
    pub expected_version: Option<&'a str>,
    pub supersedes_memory_id: Option<&'a str>,
    pub supersede_decision_kind: Option<&'a str>,
    pub supersede_expected_target_version: Option<&'a str>,
    pub category: Category,
    pub stance: Stance,
    pub title: &'a str,
    pub body: &'a str,
    pub reason: &'a str,
    pub quote: Option<&'a str>,
    pub git_branch: Option<&'a str>,
    pub confidence: f64,
    pub valid_from: Option<i64>,
    pub valid_to: Option<i64>,
    pub expires_at: Option<i64>,
    pub allow_global_policy_override: bool,
    pub refs: &'a [(RefKind, String)],
}

/// Compute canonical request hash for idempotency conflict detection.
pub fn idempotency_request_hash(input: &IdempotencyRequestInput<'_>) -> [u8; 32] {
    let mut h = CanonicalHasher::new(DOMAIN_IDEMPOTENCY_REQ);
    h.update_str(input.actor);
    h.update_str(input.scope.as_str());
    h.update_opt_str(input.project_id);
    h.update_opt_str(input.origin_project_id);
    h.update_str(input.lifecycle.as_str());
    h.update_opt_str(input.topic_key);
    h.update_opt_str(input.memory_id);
    h.update_opt_str(input.expected_version);
    h.update_opt_str(input.supersedes_memory_id);
    h.update_opt_str(input.supersede_decision_kind);
    h.update_opt_str(input.supersede_expected_target_version);
    h.update_str(input.category.as_str());
    h.update_str(input.stance.as_str());
    h.update_str(input.title);
    h.update_str(input.body);
    h.update_str(input.reason);
    h.update_opt_str(input.quote);
    h.update_opt_str(input.git_branch);
    h.update_f64(input.confidence);
    h.update_opt_i64(input.valid_from);
    h.update_opt_i64(input.valid_to);
    h.update_opt_i64(input.expires_at);
    h.update_bool(input.allow_global_policy_override);
    h.update_sorted_refs(input.refs);
    h.finalize()
}

/// Compute `evidence_stamp` covering `(dedupe_key, content_hash, author_kind, quoted_spans)`.
pub fn evidence_stamp(
    event_dedupe_key: &str,
    event_content_hash: &[u8],
    author_kind: AuthorKind,
    quoted_spans: &[QuotedSpan],
) -> [u8; 32] {
    let mut h = CanonicalHasher::new(DOMAIN_EVIDENCE_STAMP);
    h.update_str(event_dedupe_key);
    h.update_bytes(event_content_hash);
    h.update_str(author_kind.as_str());
    h.update_list_len(quoted_spans.len());
    for span in quoted_spans {
        h.update_u64(u64::try_from(span.char_start).unwrap_or(u64::MAX));
        h.update_u64(u64::try_from(span.char_end).unwrap_or(u64::MAX));
    }
    h.finalize()
}

/// Precomputed digest over all distinct reading stamps of a message (§3.9).
///
/// Computing this once per message makes combining with any individual bound reading O(1),
/// while a single distinct reading still stands for its own stamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EvidenceStampSet {
    single: Option<[u8; 32]>,
    all_digest: [u8; 32],
}

impl EvidenceStampSet {
    /// Summarize all distinct individual reading stamps once in O(N).
    pub fn from_stamps(stamps: &BTreeSet<[u8; 32]>) -> Self {
        let single = (stamps.len() == 1)
            .then(|| stamps.first().copied())
            .flatten();
        let mut h = CanonicalHasher::new(DOMAIN_EVIDENCE_STAMP_ALL);
        h.update_list_len(stamps.len());
        for stamp in stamps {
            h.update_bytes(stamp);
        }
        Self {
            single,
            all_digest: h.finalize(),
        }
    }

    /// Combine `bound` with the precomputed set digest in O(1).
    /// A single distinct stamp matching `bound` stands for itself.
    pub fn stamp_for(&self, bound: &[u8; 32]) -> [u8; 32] {
        if self.single.as_ref() == Some(bound) {
            return *bound;
        }
        let mut h = CanonicalHasher::new(DOMAIN_EVIDENCE_STAMP_SET);
        h.update_bytes(bound);
        h.update_bytes(&self.all_digest);
        h.finalize()
    }
}

/// SHA-256 of arbitrary bytes.
pub fn sha256(input: &[u8]) -> [u8; 32] {
    Sha256::digest(input).into()
}

/// Lowercase hex SHA-256 of arbitrary bytes.
pub fn sha256_hex(input: &[u8]) -> String {
    let mut stream = Sha256Stream::default();
    stream.update(input);
    stream.finish_hex()
}

/// SHA-256 of bytes that arrive in parts, e.g. for `sources.fingerprint`.
#[derive(Debug, Clone, Default)]
pub struct Sha256Stream(Sha256);

impl Sha256Stream {
    pub fn update(&mut self, part: &[u8]) {
        self.0.update(part);
    }

    pub fn finish(self) -> [u8; 32] {
        self.0.finalize().into()
    }

    /// The hash as lowercase hex.
    pub fn finish_hex(self) -> String {
        use std::fmt::Write as _;
        let mut out = String::with_capacity(64);
        for b in self.finish() {
            let _ = write!(&mut out, "{b:02x}");
        }
        out
    }
}

/// Return `sha256:<64 lowercase hex>` for hashing sensitive source locators (§3.8, M2A-06).
pub fn sha256_hex_prefixed(input: &str) -> String {
    format!("sha256:{}", sha256_hex(input.as_bytes()))
}

/// Standard RFC 2104 HMAC-SHA256 over arbitrary key and message bytes.
pub fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut key_block = [0u8; SHA256_BLOCK_SIZE];
    if key.len() > SHA256_BLOCK_SIZE {
        let hashed: [u8; 32] = Sha256::digest(key).into();
        for (dst, src) in key_block.iter_mut().zip(hashed.iter()) {
            *dst = *src;
        }
    } else {
        for (dst, src) in key_block.iter_mut().zip(key.iter()) {
            *dst = *src;
        }
    }

    let mut ipad = [0x36u8; SHA256_BLOCK_SIZE];
    let mut opad = [0x5cu8; SHA256_BLOCK_SIZE];
    for ((ip, op), &kb) in ipad.iter_mut().zip(opad.iter_mut()).zip(key_block.iter()) {
        *ip ^= kb;
        *op ^= kb;
    }

    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(message);
    let inner_digest: [u8; 32] = inner.finalize().into();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_digest);
    outer.finalize().into()
}

fn push_len_prefixed(buf: &mut Vec<u8>, bytes: &[u8]) {
    let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    buf.extend_from_slice(&len.to_le_bytes());
    buf.extend_from_slice(bytes);
}

/// Canonical HMAC-SHA256 tombstone key for a session `(provider, native_session_id)` (§3.8).
pub fn tombstone_session_hmac(key: &[u8], provider: &str, native_session_id: &str) -> [u8; 32] {
    let mut msg = Vec::with_capacity(
        DOMAIN_TOMBSTONE_SESSION.len() + provider.len() + native_session_id.len() + 24,
    );
    push_len_prefixed(&mut msg, DOMAIN_TOMBSTONE_SESSION.as_bytes());
    push_len_prefixed(&mut msg, provider.as_bytes());
    push_len_prefixed(&mut msg, native_session_id.as_bytes());
    hmac_sha256(key, &msg)
}

/// Canonical HMAC-SHA256 tombstone key for an event `(provider, dedupe_key)` (§3.8).
pub fn tombstone_event_hmac(key: &[u8], provider: &str, dedupe_key: &str) -> [u8; 32] {
    let mut msg =
        Vec::with_capacity(DOMAIN_TOMBSTONE_EVENT.len() + provider.len() + dedupe_key.len() + 24);
    push_len_prefixed(&mut msg, DOMAIN_TOMBSTONE_EVENT.as_bytes());
    push_len_prefixed(&mut msg, provider.as_bytes());
    push_len_prefixed(&mut msg, dedupe_key.as_bytes());
    hmac_sha256(key, &msg)
}

/// Canonical HMAC-SHA256 tombstone key for a memory ID (§3.10).
pub fn tombstone_memory_id_hmac(key: &[u8], memory_id: &str) -> [u8; 32] {
    let mut msg = Vec::with_capacity(DOMAIN_TOMBSTONE_MEMORY_ID.len() + memory_id.len() + 16);
    push_len_prefixed(&mut msg, DOMAIN_TOMBSTONE_MEMORY_ID.as_bytes());
    push_len_prefixed(&mut msg, memory_id.as_bytes());
    hmac_sha256(key, &msg)
}

/// Canonical HMAC-SHA256 tombstone key for a memory version's `dedupe_hash` (§3.10).
pub fn tombstone_memory_dedupe_hmac(key: &[u8], version_dedupe_hash: &[u8]) -> [u8; 32] {
    let mut msg =
        Vec::with_capacity(DOMAIN_TOMBSTONE_MEMORY_DEDUPE.len() + version_dedupe_hash.len() + 16);
    push_len_prefixed(&mut msg, DOMAIN_TOMBSTONE_MEMORY_DEDUPE.as_bytes());
    push_len_prefixed(&mut msg, version_dedupe_hash);
    hmac_sha256(key, &msg)
}

/// Canonical HMAC-SHA256 locator key for an external memory import row (§2.2).
pub fn import_locator_hmac(key: &[u8], source: &str, locator: &str) -> [u8; 32] {
    let mut msg =
        Vec::with_capacity(DOMAIN_IMPORT_LOCATOR.len() + source.len() + locator.len() + 24);
    push_len_prefixed(&mut msg, DOMAIN_IMPORT_LOCATOR.as_bytes());
    push_len_prefixed(&mut msg, source.as_bytes());
    push_len_prefixed(&mut msg, locator.as_bytes());
    hmac_sha256(key, &msg)
}

/// Canonical HMAC-SHA256 content digest for an external memory import row (§2.2, §2.3).
pub fn import_content_hmac(key: &[u8], category: Category, title: &str, body: &str) -> [u8; 32] {
    let cat = category.as_str();
    let mut msg =
        Vec::with_capacity(DOMAIN_IMPORT_CONTENT.len() + cat.len() + title.len() + body.len() + 32);
    push_len_prefixed(&mut msg, DOMAIN_IMPORT_CONTENT.as_bytes());
    push_len_prefixed(&mut msg, cat.as_bytes());
    push_len_prefixed(&mut msg, title.as_bytes());
    push_len_prefixed(&mut msg, body.as_bytes());
    hmac_sha256(key, &msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_dedupe<'a>() -> DedupeHashInput<'a> {
        DedupeHashInput {
            provider: Some("claude_code"),
            native_session_id: Some("sess-1"),
            scope: Scope::Global,
            project_id: None,
            topic_key: None,
            memory_id: None,
            base_version_id: None,
            supersedes_memory_id: None,
            origin_project_id: None,
            category: Category::Decision,
            stance: Stance::Affirmed,
            lifecycle: Lifecycle::Durable,
            title: "t",
            body: "b",
            quote: None,
            refs: &[],
            valid_from: None,
            valid_to: None,
            requested_expires_at: None,
        }
    }

    #[test]
    fn field_boundary_splits_never_collide() {
        let a = content_hash(&ContentHashInput {
            category: Category::Fact,
            stance: Stance::Affirmed,
            title: "ab",
            body: "c",
            valid_from: None,
            valid_to: None,
            expires_at: None,
        });
        let b = content_hash(&ContentHashInput {
            category: Category::Fact,
            stance: Stance::Affirmed,
            title: "a",
            body: "bc",
            valid_from: None,
            valid_to: None,
            expires_at: None,
        });
        assert_ne!(a, b);

        // expires_at is bound into content_hash (§3.3).
        let c = content_hash(&ContentHashInput {
            category: Category::Fact,
            stance: Stance::Affirmed,
            title: "ab",
            body: "c",
            valid_from: None,
            valid_to: None,
            expires_at: Some(9_999),
        });
        assert_ne!(a, c);

        let mut d1 = base_dedupe();
        d1.provider = Some("ab");
        d1.native_session_id = Some("c");
        let mut d2 = base_dedupe();
        d2.provider = Some("a");
        d2.native_session_id = Some("bc");
        assert_ne!(dedupe_hash(&d1), dedupe_hash(&d2));
    }

    #[test]
    fn none_and_empty_string_optional_fields_hash_differently() {
        let mut d_none = base_dedupe();
        d_none.provider = None;
        d_none.native_session_id = None;
        let mut d_empty = base_dedupe();
        d_empty.provider = Some("");
        d_empty.native_session_id = None;
        assert_ne!(dedupe_hash(&d_none), dedupe_hash(&d_empty));
    }

    #[test]
    fn dedupe_hash_includes_supersede_origin_quote_sorted_refs_and_expiry() {
        let base = base_dedupe();
        let h_base = dedupe_hash(&base);

        let mut diff_sup = base;
        diff_sup.supersedes_memory_id = Some("m0");
        assert_ne!(h_base, dedupe_hash(&diff_sup));

        let mut diff_origin = base;
        diff_origin.origin_project_id = Some("p1");
        assert_ne!(h_base, dedupe_hash(&diff_origin));

        let mut diff_quote = base;
        diff_quote.quote = Some("quoted");
        assert_ne!(h_base, dedupe_hash(&diff_quote));

        let mut diff_exp = base;
        diff_exp.requested_expires_at = Some(5_000);
        assert_ne!(h_base, dedupe_hash(&diff_exp));

        let refs_ab = vec![
            (RefKind::File, "a.rs".to_string()),
            (RefKind::Tag, "b".to_string()),
            (RefKind::File, "a.rs".to_string()),
        ];
        let refs_ba = vec![
            (RefKind::Tag, "b".to_string()),
            (RefKind::File, "a.rs".to_string()),
        ];
        let mut r1 = base;
        r1.refs = &refs_ab;
        let mut r2 = base;
        r2.refs = &refs_ba;
        assert_eq!(dedupe_hash(&r1), dedupe_hash(&r2));
        assert_ne!(h_base, dedupe_hash(&r1));
    }

    #[test]
    fn evidence_stamp_reflects_spans_and_author() {
        let s1 = evidence_stamp("k1", b"hash", AuthorKind::Human, &[]);
        let s2 = evidence_stamp("k1", b"hash", AuthorKind::Agent, &[]);
        let s3 = evidence_stamp("k1", b"hash", AuthorKind::Human, &[QuotedSpan::new(0, 5)]);
        assert_ne!(s1, s2);
        assert_ne!(s1, s3);

        let only_s1 = BTreeSet::from([s1]);
        assert_eq!(EvidenceStampSet::from_stamps(&only_s1).stamp_for(&s1), s1);

        let pair = BTreeSet::from([s1, s3]);
        let bound_s1 = EvidenceStampSet::from_stamps(&pair).stamp_for(&s1);
        let bound_s3 = EvidenceStampSet::from_stamps(&pair).stamp_for(&s3);
        assert_ne!(bound_s1, bound_s3);
        assert_ne!(bound_s1, s1);
        assert_ne!(bound_s3, s3);

        let triple = EvidenceStampSet::from_stamps(&BTreeSet::from([s1, s2, s3]));
        assert_ne!(triple.stamp_for(&s1), bound_s1);
        assert_ne!(triple.stamp_for(&s1), triple.stamp_for(&s2));
    }

    #[test]
    fn evidence_stamp_set_consumes_exact_n_inputs_and_constant_stamp_for() {
        for n in [0usize, 1, 2, 100, 200, 400, 800, 1_600] {
            let stamps: BTreeSet<[u8; 32]> = (0..n).map(|i| sha256(&i.to_le_bytes())).collect();
            assert_eq!(stamps.len(), n);

            let _ = take_hash_byte_updates();
            let set = EvidenceStampSet::from_stamps(&stamps);
            let consumed = take_hash_byte_updates();
            assert_eq!(
                consumed, n,
                "from_stamps({n}) must consume exactly {n} stamp inputs, got {consumed}"
            );

            if let Some(first) = stamps.first() {
                let _ = take_hash_byte_updates();
                let _ = set.stamp_for(first);
                let per_lookup = take_hash_byte_updates();
                let expected = if n == 1 { 0 } else { 2 };
                assert_eq!(
                    per_lookup, expected,
                    "stamp_for on set of {n} must stay constant ({expected}), got {per_lookup}"
                );
            }
            if let Some(last) = stamps.last() {
                let _ = take_hash_byte_updates();
                let _ = set.stamp_for(last);
                let per_lookup = take_hash_byte_updates();
                let expected = if n == 1 { 0 } else { 2 };
                assert_eq!(
                    per_lookup, expected,
                    "stamp_for(last) on set of {n} must stay constant ({expected}), got {per_lookup}"
                );
            }
        }
    }

    #[test]
    fn hmac_sha256_matches_rfc_4231_test_vectors() {
        fn to_hex(bytes: &[u8; 32]) -> String {
            let mut s = String::with_capacity(64);
            for b in bytes {
                use std::fmt::Write as _;
                let _ = write!(&mut s, "{b:02x}");
            }
            s
        }

        // RFC 4231 Test Case 1
        let k1 = [0x0bu8; 20];
        let d1 = b"Hi There";
        assert_eq!(
            to_hex(&hmac_sha256(&k1, d1)),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );

        // RFC 4231 Test Case 2
        let k2 = b"Jefe";
        let d2 = b"what do ya want for nothing?";
        assert_eq!(
            to_hex(&hmac_sha256(k2, d2)),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );

        // RFC 4231 Test Case 6 (key longer than 64-byte SHA-256 block)
        let k6 = [0xaau8; 131];
        let d6 = b"Test Using Larger Than Block-Size Key - Hash Key First";
        assert_eq!(
            to_hex(&hmac_sha256(&k6, d6)),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
    }

    #[test]
    fn tombstone_hmacs_are_domain_separated_and_split_resistant() {
        let key = [0x42u8; 32];
        let s1 = tombstone_session_hmac(&key, "claude_code", "k1");
        let e1 = tombstone_event_hmac(&key, "claude_code", "k1");
        assert_ne!(s1, e1);

        assert_ne!(
            tombstone_event_hmac(&key, "ab", "c"),
            tombstone_event_hmac(&key, "a", "bc")
        );
        assert_ne!(
            tombstone_memory_id_hmac(&key, "m1"),
            tombstone_memory_dedupe_hmac(&key, b"m1")
        );
        assert_ne!(
            tombstone_event_hmac(&[0x42u8; 32], "claude_code", "k1"),
            tombstone_event_hmac(&[0x43u8; 32], "claude_code", "k1")
        );
        assert_ne!(
            import_locator_hmac(&key, "claude_memory", "a/b.md"),
            import_locator_hmac(&key, "claude_memory", "a/c.md")
        );
        assert_ne!(
            import_locator_hmac(&key, "ab", "c"),
            import_locator_hmac(&key, "a", "bc")
        );
        assert_ne!(
            import_content_hmac(&key, Category::Fact, "t", "b"),
            import_content_hmac(&key, Category::Preference, "t", "b")
        );
        assert_ne!(
            import_content_hmac(&key, Category::Fact, "ab", "c"),
            import_content_hmac(&key, Category::Fact, "a", "bc")
        );
    }
}
