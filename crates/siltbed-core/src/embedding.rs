//! What makes two embedding vectors comparable, and the checks every provider's output must pass
//! (`docs/MODULES_AND_ACCESS.md` §4).

use thiserror::Error;

use crate::hash::{CanonicalHasher, sha256_hex};

const DOMAIN_EMBED_SPEC: &str = "siltbed:embed_spec:v1";

/// Version of how entity texts become embedding inputs: chunking, trimming, and splitting.
/// Vectors computed from differently cut texts belong in different vector stores.
pub const EMBED_INPUT_VERSION: u32 = 1;

/// Whether a text is searched with, or searched for. Many models want a different prefix for each.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EmbedKind {
    Query,
    Document,
}

/// How one vector is made from the hidden states of all tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Pooling {
    Mean,
    LastToken,
    /// Decided by a remote provider.
    Provider,
}

impl Pooling {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Mean => "mean",
            Self::LastToken => "last_token",
            Self::Provider => "provider",
        }
    }
}

/// Decides whether vectors can be compared; if any field changes, they are a different set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbedSpec {
    pub provider: String,
    pub model: String,
    pub revision: String,
    pub dimensions: usize,
    pub max_tokens: usize,
    pub query_prefix: String,
    pub document_prefix: String,
    pub pooling: Pooling,
}

impl EmbedSpec {
    /// Name of this set of vectors: 64 lowercase hex digits.
    pub fn id(&self) -> String {
        let mut h = CanonicalHasher::new(DOMAIN_EMBED_SPEC);
        h.update_u64(u64::from(EMBED_INPUT_VERSION));
        h.update_str(&self.provider);
        h.update_str(&self.model);
        h.update_str(&self.revision);
        h.update_u64(self.dimensions as u64);
        h.update_u64(self.max_tokens as u64);
        h.update_str(&self.query_prefix);
        h.update_str(&self.document_prefix);
        h.update_str(self.pooling.as_str());
        sha256_hex(&h.finalize())
    }

    pub fn prefix(&self, kind: EmbedKind) -> &str {
        match kind {
            EmbedKind::Query => &self.query_prefix,
            EmbedKind::Document => &self.document_prefix,
        }
    }
}

/// Immutable batch of texts that passed `siltbed-store`'s live egress check against `store.db`
/// (`embedding_consent`, project allowlist, `no_egress`, and latest-rule redaction, §4.7).
///
/// The HTTP embedding client only accepts this type for user data so unverified text cannot be
/// passed directly to a remote endpoint.
#[derive(Clone, PartialEq, Eq)]
pub struct VerifiedEgressTexts {
    spec_id: String,
    consent_revision: i64,
    kind: EmbedKind,
    texts: Vec<String>,
}

impl std::fmt::Debug for VerifiedEgressTexts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VerifiedEgressTexts")
            .field("spec_id", &self.spec_id)
            .field("consent_revision", &self.consent_revision)
            .field("kind", &self.kind)
            .field("count", &self.texts.len())
            .finish()
    }
}

impl VerifiedEgressTexts {
    /// Construct a verified egress batch. Only `siltbed-store::egress` should call this after
    /// verifying consent, project eligibility, and latest-rule redaction in a live read snapshot.
    #[doc(hidden)]
    pub fn from_store_egress_check(
        spec_id: String,
        consent_revision: i64,
        kind: EmbedKind,
        texts: Vec<String>,
    ) -> Self {
        Self {
            spec_id,
            consent_revision,
            kind,
            texts,
        }
    }

    pub fn spec_id(&self) -> &str {
        &self.spec_id
    }

    pub const fn consent_revision(&self) -> i64 {
        self.consent_revision
    }

    pub const fn kind(&self) -> EmbedKind {
        self.kind
    }

    pub fn texts(&self) -> &[String] {
        &self.texts
    }

    pub fn total_chars(&self) -> usize {
        self.texts.iter().map(|t| t.chars().count()).sum()
    }
}

/// Why a provider's output cannot be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum BadVectors {
    #[error("the number of vectors does not match the number of texts")]
    Count,
    #[error("a vector has the wrong number of dimensions")]
    Dimensions,
    #[error("a vector has a component that is not finite")]
    NotFinite,
    #[error("a vector is zero")]
    Zero,
}

/// Check what a provider returned for `texts` texts, and scale every vector to unit length.
pub fn check_and_normalize(
    mut vectors: Vec<Vec<f32>>,
    texts: usize,
    dimensions: usize,
) -> Result<Vec<Vec<f32>>, BadVectors> {
    if vectors.len() != texts {
        return Err(BadVectors::Count);
    }
    for vector in &mut vectors {
        if vector.len() != dimensions {
            return Err(BadVectors::Dimensions);
        }
        if !vector.iter().all(|x| x.is_finite()) {
            return Err(BadVectors::NotFinite);
        }
        // Squares of finite f32 values cannot overflow f64.
        let norm = vector
            .iter()
            .map(|x| f64::from(*x) * f64::from(*x))
            .sum::<f64>()
            .sqrt();
        if norm == 0.0 {
            return Err(BadVectors::Zero);
        }
        for x in vector.iter_mut() {
            #[allow(clippy::cast_possible_truncation)]
            {
                *x = (f64::from(*x) / norm) as f32;
            }
        }
    }
    Ok(vectors)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> EmbedSpec {
        EmbedSpec {
            provider: "builtin".into(),
            model: "m".into(),
            revision: "r".into(),
            dimensions: 2,
            max_tokens: 512,
            query_prefix: "query: ".into(),
            document_prefix: "passage: ".into(),
            pooling: Pooling::Mean,
        }
    }

    #[test]
    fn every_field_of_the_spec_changes_its_id() {
        let changes: [fn(&mut EmbedSpec); 8] = [
            |s| s.provider.push('x'),
            |s| s.model.push('x'),
            |s| s.revision.push('x'),
            |s| s.dimensions += 1,
            |s| s.max_tokens += 1,
            |s| s.query_prefix.push('x'),
            |s| s.document_prefix.push('x'),
            |s| s.pooling = Pooling::LastToken,
        ];
        let mut ids = std::collections::BTreeSet::from([spec().id()]);
        for change in changes {
            let mut other = spec();
            change(&mut other);
            ids.insert(other.id());
        }
        assert_eq!(ids.len(), 9);
        assert!(
            ids.iter()
                .all(|id| id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()))
        );
    }

    #[test]
    fn output_is_checked_and_normalized() {
        let ok = check_and_normalize(vec![vec![3.0, 4.0], vec![f32::MAX, 0.0]], 2, 2).unwrap();
        assert!((ok[0][0] - 0.6).abs() < 1e-6 && (ok[0][1] - 0.8).abs() < 1e-6);
        assert!((ok[1][0] - 1.0).abs() < 1e-6);
        for (vectors, expected) in [
            (vec![], BadVectors::Count),
            (vec![vec![1.0]], BadVectors::Dimensions),
            (vec![vec![1.0, f32::NAN]], BadVectors::NotFinite),
            (vec![vec![0.0, 0.0]], BadVectors::Zero),
        ] {
            assert_eq!(check_and_normalize(vectors, 1, 2), Err(expected));
        }
    }
}
