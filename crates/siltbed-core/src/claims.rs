//! What a session claims about a message, and how several claims about it merge (§3.8).

use std::cmp::Ordering;

use crate::ingest::{is_author_pending, is_t3_verdict};
use crate::model::{AuthorKind, OriginKind, QuotedSpan, merge_quoted_spans};

/// The basis if a transcript has two versions of a message, and so does not tell which of them the
/// user wrote.
const CONTENT_CONFLICT_BASIS: &str = "content_conflict";

/// Whether a transcript contradicted itself on what a message says (§3.8, §3.9).
pub fn is_content_conflict(author_basis: &str) -> bool {
    author_basis == CONTENT_CONFLICT_BASIS
}

/// Who wrote a message, and how that is known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Author {
    pub kind: AuthorKind,
    pub origin: OriginKind,
    pub basis: String,
}

/// How much a claim about the author weighs against others under the same versions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Weight {
    Pending,
    /// The transcript takes it for the words of the user.
    Human,
    T3Verdict,
    /// The transcript says that somebody else wrote it, or contradicts itself.
    Settled,
}

impl Author {
    fn weight(&self) -> Weight {
        if is_author_pending(&self.basis) {
            Weight::Pending
        } else if is_t3_verdict(&self.basis) {
            Weight::T3Verdict
        } else if self.kind == AuthorKind::Human {
            Weight::Human
        } else {
            Weight::Settled
        }
    }
}

/// The versions of what read a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Versions {
    pub parser: i64,
    pub author_rule: i64,
    pub redactor: i64,
}

impl Versions {
    /// `Less` if any of them is lower, since something would be lost then.
    fn compare(self, old: Self) -> Ordering {
        let parts = [
            self.parser.cmp(&old.parser),
            self.author_rule.cmp(&old.author_rule),
            self.redactor.cmp(&old.redactor),
        ];
        parts
            .into_iter()
            .min_by_key(|part| match part {
                Ordering::Less => 0,
                Ordering::Greater => 1,
                Ordering::Equal => 2,
            })
            .unwrap_or(Ordering::Equal)
    }
}

/// What a transcript says about a message, as far as it matters for merging.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claim {
    /// See [`crate::ingest::event_content_hash`].
    pub content_hash: [u8; 32],
    pub occurred_at: Option<i64>,
    pub author: Author,
    pub quoted_spans: Vec<QuotedSpan>,
    pub t3_quoted_spans: Vec<QuotedSpan>,
    pub versions: Versions,
}

/// What came of merging a claim into the one before.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Merged {
    /// The newer one replaced the text. All else that its transcript says counts as well.
    Replaced,
    /// The text is the same.
    Agreed,
    /// The newer one was read under older versions, and ignored.
    Outdated,
    /// The texts differ under the same versions. The first one stays.
    Contradicted,
}

impl Claim {
    /// The session says the message once more.
    ///
    /// Going through the same claims again changes nothing, and neither does when T3 Code judged
    /// in between, as long as it judges once more in the end.
    pub fn merge(&mut self, new: Self) -> Merged {
        let is_same_text =
            self.content_hash == new.content_hash && self.occurred_at == new.occurred_at;
        match new.versions.compare(self.versions) {
            Ordering::Less => Merged::Outdated,
            Ordering::Greater => {
                // When only the parser or redactor upgraded (content, time, and author_rule
                // unchanged), keep a prior T3 verdict in play and settle it against the new
                // author using the normal weight rules so declaration order cannot erase it (§3.8).
                let keep_t3_in_play = is_same_text
                    && new.versions.author_rule == self.versions.author_rule
                    && self.author.weight() == Weight::T3Verdict;
                let old = std::mem::replace(self, new);
                if keep_t3_in_play {
                    let new_author = std::mem::replace(&mut self.author, old.author);
                    let new_t3_spans =
                        std::mem::replace(&mut self.t3_quoted_spans, old.t3_quoted_spans);
                    self.settle_author(new_author, new_t3_spans);
                } else if !is_t3_verdict(&self.author.basis) {
                    self.t3_quoted_spans.clear();
                }
                Merged::Replaced
            }
            Ordering::Equal if is_same_text => {
                self.quote_also(&new.quoted_spans);
                self.settle_author(new.author, new.t3_quoted_spans);
                Merged::Agreed
            }
            Ordering::Equal => {
                // Even if the kept wording was non-human, the discarded wording could have been
                // quoted elsewhere; clearing T3 spans keeps the outcome independent of prior T3
                // runs while preserving transcript-marked paste spans.
                self.author = Author {
                    kind: AuthorKind::Unknown,
                    origin: OriginKind::Unknown,
                    basis: CONTENT_CONFLICT_BASIS.to_string(),
                };
                self.t3_quoted_spans.clear();
                Merged::Contradicted
            }
        }
    }

    /// Decide who wrote a text and update `t3_quoted_spans` under the normal weight hierarchy.
    ///
    /// `t3_quoted_spans` belongs strictly to a T3 verdict and is replaced whenever the author
    /// changes. Transcript-marked `quoted_spans` are handled by callers (unioned under equal
    /// versions, replaced on parser upgrade).
    fn settle_author(&mut self, author: Author, t3_quoted_spans: Vec<QuotedSpan>) {
        let (old, new) = (self.author.weight(), author.weight());
        let is_taken = new > old || (new == old && new == Weight::T3Verdict);
        if is_taken {
            self.author = author;
            self.t3_quoted_spans = if new == Weight::T3Verdict {
                t3_quoted_spans
            } else {
                Vec::new()
            };
        }
    }

    fn quote_also(&mut self, spans: &[QuotedSpan]) {
        self.quoted_spans = merge_quoted_spans(&[self.quoted_spans.as_slice(), spans].concat());
    }

    /// Revoke an uncorroborated pending or T3 verdict to [`Author::t3_unmatched`], clearing
    /// `t3_quoted_spans` while leaving content, transcript-marked `quoted_spans`, and versions
    /// intact (§3.8). Returns `false` if nothing changed or the transcript itself decided the
    /// author.
    pub fn revoke_t3_verdict(&mut self) -> bool {
        if !is_author_pending(&self.author.basis) && !is_t3_verdict(&self.author.basis) {
            return false;
        }
        let target = Author::t3_unmatched();
        if self.author == target && self.t3_quoted_spans.is_empty() {
            return false;
        }
        self.author = target;
        self.t3_quoted_spans.clear();
        true
    }
}

/// Basis when T3 Code was consulted and no record supports the message (§3.8, §3.12).
pub const T3_UNMATCHED_BASIS: &str = "t3_unmatched";

impl Author {
    /// The single authoritative definition of the `t3_unmatched` author shared by adapters and
    /// store (§3.8, §3.12).
    pub fn t3_unmatched() -> Self {
        Self {
            kind: AuthorKind::Unknown,
            origin: OriginKind::Unknown,
            basis: T3_UNMATCHED_BASIS.to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claim_with(
        kind: AuthorKind,
        origin: OriginKind,
        basis: &str,
        quoted: &[QuotedSpan],
        t3_quoted: &[QuotedSpan],
    ) -> Claim {
        Claim {
            content_hash: [1u8; 32],
            occurred_at: Some(1_000),
            author: Author {
                kind,
                origin,
                basis: basis.to_string(),
            },
            quoted_spans: quoted.to_vec(),
            t3_quoted_spans: t3_quoted.to_vec(),
            versions: Versions {
                parser: 2,
                author_rule: 1,
                redactor: 1,
            },
        }
    }

    #[test]
    fn revoke_t3_verdict_transitions_pending_and_t3_only() {
        let q = [QuotedSpan::new(0, 3)];
        let t3q = [QuotedSpan::new(4, 8)];

        for (kind, origin, basis) in [
            (AuthorKind::Unknown, OriginKind::Unknown, "sdk_unattributed"),
            (AuthorKind::Unknown, OriginKind::Unknown, "t3_unattributed"),
            (AuthorKind::Human, OriginKind::Direct, "t3_user_web"),
            (AuthorKind::Agent, OriginKind::Delegated, "t3_agent"),
            (AuthorKind::Harness, OriginKind::Unknown, "t3_notification"),
            (AuthorKind::Unknown, OriginKind::Unknown, "t3_ambiguous"),
            (AuthorKind::Unknown, OriginKind::Unknown, "t3_import"),
            (AuthorKind::Unknown, OriginKind::Unknown, "t3_unrecognized"),
        ] {
            let mut claim = claim_with(kind, origin, basis, &q, &t3q);
            let before_hash = claim.content_hash;
            let before_at = claim.occurred_at;
            let before_ver = claim.versions;
            assert!(claim.revoke_t3_verdict(), "{basis}");
            assert_eq!(claim.author, Author::t3_unmatched(), "{basis}");
            assert_eq!(claim.quoted_spans, q, "{basis}");
            assert!(claim.t3_quoted_spans.is_empty(), "{basis}");
            assert_eq!(claim.content_hash, before_hash, "{basis}");
            assert_eq!(claim.occurred_at, before_at, "{basis}");
            assert_eq!(claim.versions, before_ver, "{basis}");
            // Second revocation is a no-op.
            assert!(!claim.revoke_t3_verdict(), "{basis} second");
        }

        // Already `t3_unmatched` with leftover `t3_quoted_spans` still clears them once.
        let mut stale_spans = claim_with(
            AuthorKind::Unknown,
            OriginKind::Unknown,
            T3_UNMATCHED_BASIS,
            &q,
            &t3q,
        );
        assert!(stale_spans.revoke_t3_verdict());
        assert_eq!(stale_spans.t3_quoted_spans, Vec::new());
        assert!(!stale_spans.revoke_t3_verdict());

        // Transcript-claimed human or settled authors are never touched.
        for (kind, origin, basis) in [
            (AuthorKind::Human, OriginKind::Direct, "origin_human"),
            (AuthorKind::Human, OriginKind::Direct, "codex_interactive"),
            (AuthorKind::Human, OriginKind::Direct, "agy_user_explicit"),
            (AuthorKind::Harness, OriginKind::Unknown, "is_meta"),
            (AuthorKind::Agent, OriginKind::Direct, "role_assistant"),
            (AuthorKind::Unknown, OriginKind::Unknown, "content_conflict"),
            (
                AuthorKind::Unknown,
                OriginKind::Unknown,
                "client_id_conflict",
            ),
            (AuthorKind::Unknown, OriginKind::Unknown, "unattributed"),
        ] {
            let mut claim = claim_with(kind, origin, basis, &q, &[]);
            let before = claim.clone();
            assert!(!claim.revoke_t3_verdict(), "{basis}");
            assert_eq!(claim, before, "{basis}");
        }
    }

    fn make_claim(
        author: (AuthorKind, OriginKind, &str),
        quoted: &[QuotedSpan],
        t3_quoted: &[QuotedSpan],
        versions: (i64, i64, i64),
    ) -> Claim {
        Claim {
            content_hash: [7u8; 32],
            occurred_at: Some(1_800),
            author: Author {
                kind: author.0,
                origin: author.1,
                basis: author.2.to_string(),
            },
            quoted_spans: quoted.to_vec(),
            t3_quoted_spans: t3_quoted.to_vec(),
            versions: Versions {
                parser: versions.0,
                author_rule: versions.1,
                redactor: versions.2,
            },
        }
    }

    fn permutations<T: Clone>(items: &[T]) -> Vec<Vec<T>> {
        if items.len() <= 1 {
            return vec![items.to_vec()];
        }
        let mut out = Vec::new();
        for i in 0..items.len() {
            let mut rest = items.to_vec();
            let head = rest.remove(i);
            for mut tail in permutations(&rest) {
                tail.insert(0, head.clone());
                out.push(tail);
            }
        }
        out
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn parser_upgrade_keeps_t3_verdict_and_is_order_independent() {
        let old_authors = [
            (AuthorKind::Unknown, OriginKind::Unknown, "sdk_unattributed"),
            (AuthorKind::Unknown, OriginKind::Unknown, "t3_unattributed"),
            (AuthorKind::Human, OriginKind::Direct, "origin_human"),
            (AuthorKind::Agent, OriginKind::Delegated, "t3_agent"),
            (AuthorKind::Human, OriginKind::Direct, "t3_user_web"),
            (AuthorKind::Unknown, OriginKind::Unknown, "t3_ambiguous"),
            (AuthorKind::Unknown, OriginKind::Unknown, "t3_unmatched"),
            (AuthorKind::Harness, OriginKind::Unknown, "is_meta"),
            (AuthorKind::Unknown, OriginKind::Unknown, "content_conflict"),
        ];
        let new_pool = [
            (
                (AuthorKind::Unknown, OriginKind::Unknown, "sdk_unattributed"),
                vec![QuotedSpan::new(0, 2)],
                vec![],
            ),
            (
                (AuthorKind::Human, OriginKind::Direct, "origin_human"),
                vec![QuotedSpan::new(2, 4)],
                vec![],
            ),
            (
                (AuthorKind::Harness, OriginKind::Unknown, "is_meta"),
                vec![QuotedSpan::new(4, 6)],
                vec![],
            ),
            (
                (AuthorKind::Human, OriginKind::Direct, "t3_user_web"),
                vec![QuotedSpan::new(6, 8)],
                vec![QuotedSpan::new(10, 14)],
            ),
            (
                (AuthorKind::Unknown, OriginKind::Unknown, "t3_unmatched"),
                vec![QuotedSpan::new(8, 10)],
                vec![QuotedSpan::new(12, 16)],
            ),
        ];
        let version_upgrades = [(2, 1, 1), (1, 2, 1), (1, 1, 2)];

        for old_a in old_authors {
            let old_t3_spans = if is_t3_verdict(old_a.2) {
                vec![QuotedSpan::new(20, 25)]
            } else {
                vec![]
            };
            let base = make_claim(old_a, &[QuotedSpan::new(0, 1)], &old_t3_spans, (1, 1, 1));

            for ver in version_upgrades {
                // All 2-element and 3-element subsets without two distinct T3 verdicts
                // (T3 vs T3 intentionally takes the later verdict).
                for i in 0..new_pool.len() {
                    for j in i + 1..new_pool.len() {
                        let subsets: Vec<Vec<usize>> = std::iter::once(vec![i, j])
                            .chain((j + 1..new_pool.len()).map(|k| vec![i, j, k]))
                            .collect();
                        for subset in subsets {
                            let t3_count = subset
                                .iter()
                                .filter(|&&idx| is_t3_verdict(new_pool[idx].0.2))
                                .count();
                            if t3_count > 1 {
                                continue;
                            }
                            let claims: Vec<Claim> = subset
                                .iter()
                                .map(|&idx| {
                                    make_claim(
                                        new_pool[idx].0,
                                        &new_pool[idx].1,
                                        &new_pool[idx].2,
                                        ver,
                                    )
                                })
                                .collect();

                            let mut expected: Option<Claim> = None;
                            for perm in permutations(&claims) {
                                let mut settled = base.clone();
                                for c in &perm {
                                    settled.merge(c.clone());
                                }
                                // Replaying the same sequence changes nothing.
                                let before_replay = settled.clone();
                                for c in &perm {
                                    settled.merge(c.clone());
                                }
                                assert_eq!(
                                    settled, before_replay,
                                    "replay changed state for old={old_a:?} ver={ver:?} perm={perm:?}"
                                );
                                if let Some(ref exp) = expected {
                                    assert_eq!(
                                        &settled, exp,
                                        "order changed state for old={old_a:?} ver={ver:?}"
                                    );
                                } else {
                                    expected = Some(settled);
                                }
                            }
                            // Specifically check parser/redactor upgrade with same author_rule:
                            // prior T3 verdict beats pending and transcript-human.
                            if is_t3_verdict(old_a.2) && ver.1 == 1 {
                                let has_stronger = subset.iter().any(|&idx| {
                                    let (kind, _, basis) = new_pool[idx].0;
                                    is_t3_verdict(basis)
                                        || (!is_author_pending(basis) && kind != AuthorKind::Human)
                                });
                                let exp = expected.as_ref().unwrap();
                                if !has_stronger {
                                    assert_eq!(
                                        exp.author, base.author,
                                        "old={old_a:?} ver={ver:?}"
                                    );
                                    assert_eq!(
                                        exp.t3_quoted_spans, old_t3_spans,
                                        "old={old_a:?} ver={ver:?}"
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
