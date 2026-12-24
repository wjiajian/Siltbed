//! What a session claims about a message, and how several claims about it merge (§3.8).

use std::cmp::Ordering;

use crate::ingest::{is_author_pending, is_t3_verdict};
use crate::model::{AuthorKind, OriginKind, QuotedSpan, merge_quoted_spans};

/// The basis if a transcript has two versions of a message, and so does not tell which of them the
/// user wrote.
const CONTENT_CONFLICT_BASIS: &str = "content_conflict";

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
                // Not finding the message in T3 Code this time is no reason to forget what it said.
                let keeps_author = is_same_text
                    && new.versions.author_rule == self.versions.author_rule
                    && new.author.weight() == Weight::Pending
                    && self.author.weight() == Weight::T3Verdict;
                let old = std::mem::replace(self, new);
                if keeps_author {
                    self.author = old.author;
                    self.quote_also(&old.quoted_spans);
                }
                Merged::Replaced
            }
            Ordering::Equal if is_same_text => {
                self.settle_author(new.author, new.quoted_spans);
                Merged::Agreed
            }
            Ordering::Equal => {
                if self.author.weight() < Weight::Settled {
                    self.author = Author {
                        kind: AuthorKind::Unknown,
                        origin: OriginKind::Unknown,
                        basis: CONTENT_CONFLICT_BASIS.to_string(),
                    };
                    // None of it counts as the words of the user now, whatever is quoted. What T3
                    // Code said is quoted would tell whether it judged before.
                    self.quoted_spans.clear();
                }
                Merged::Contradicted
            }
        }
    }

    /// Decide who wrote a text and what in it is quoted, when the same rules judge it once more.
    ///
    /// T3 Code judges by all it knows each time, starting from what the transcript says is quoted,
    /// so its last verdict replaces the one before. Otherwise a text may only turn out not to be
    /// the words of the user, never to be them after all. Once the transcript has settled that, no
    /// other claim leaves a trace.
    fn settle_author(&mut self, author: Author, quoted_spans: Vec<QuotedSpan>) {
        let (old, new) = (self.author.weight(), author.weight());
        if old == Weight::Settled && new < old {
            return;
        }
        let is_taken = new > old || (new == old && new == Weight::T3Verdict);
        if is_taken && new >= Weight::T3Verdict {
            self.quoted_spans = quoted_spans;
        } else {
            self.quote_also(&quoted_spans);
        }
        if is_taken {
            self.author = author;
        }
    }

    fn quote_also(&mut self, spans: &[QuotedSpan]) {
        self.quoted_spans = merge_quoted_spans(&[self.quoted_spans.as_slice(), spans].concat());
    }
}
