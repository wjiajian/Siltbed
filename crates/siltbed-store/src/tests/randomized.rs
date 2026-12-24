//! Multi-seed (>= 2000 steps total) randomized combined-operation sequence test
//! enforcing all §4 M1 invariants independently from SQLite after every step.
//!
//! Independence guarantees (Round 6 B2/B3):
//! - Uses a fixed hand-annotated corpus and an independent `EventOracle` that tracks
//!   post-binding event edits directly; NEVER imports or calls production
//!   `evidence_stamp`, `expand_to_sentence_bounds`, `normalize_quote`,
//!   `slice_by_char_span`, or `EffectiveBasis::is_human_verified`.
//! - Uses independent literal window bounds (`86_400_000` ms / `120_000` ms).
//! - Counts `event_rebindings`, `multi_version_supersedes`, and `session_reassignments`
//!   strictly from observed before/after SQLite state changes.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::str::FromStr;
use std::time::Instant;

use rusqlite::{OptionalExtension, params};
use siltbed_core::bootstrap::render_bootstrap;
use siltbed_core::ids::{EventId, MemoryId, ProjectId, VersionId};
use siltbed_core::model::{
    AuthorKind, EffectiveBasis, HeadState, Lifecycle, QuotedSpan, Scope, Stance, TranscriptRole,
};
use siltbed_core::trust::{PromotionDenialReason, WriteActor};

use super::{
    EventSeed, base_project_req, insert_project_with_egress, insert_session_event, sha256_bytes,
};
use crate::types::{
    ApplyEvidenceVerificationRequest, EvidenceMatchInput, RecheckEvidenceOutcome,
    VerifyEvidenceOutcome,
};
use crate::{
    ApproveOutcome, ArchiveRequest, BootstrapQuery, DismissArchiveOutcome, PendingReviewFilter,
    RememberOutcome, SupersedeDecision, TruthStore,
};

/// Literal oracle time window constants (§3.9: 24h lookback, 2m lookahead) —
/// deliberately NOT imported from production code.
const ORACLE_WINDOW_BEFORE_MS: i64 = 86_400_000;
const ORACLE_WINDOW_AFTER_MS: i64 = 120_000;

pub(super) struct XorShift64(pub(super) u64);

impl XorShift64 {
    pub(super) fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    pub(super) fn next_usize(&mut self, bound: usize) -> usize {
        if bound == 0 {
            return 0;
        }
        usize::try_from(self.next_u64() % (bound as u64)).unwrap()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StepKind {
    NonHuman,
    HumanUnpin,
    HumanOther,
    HumanPurge,
}

#[derive(Debug, Clone)]
pub(super) struct MemorySnap {
    pub(super) id: String,
    pub(super) scope: Scope,
    pub(super) project_id: Option<String>,
    pub(super) lifecycle: Lifecycle,
    pub(super) head_version_id: String,
    pub(super) head_state: HeadState,
    pub(super) effective_version_id: Option<String>,
    pub(super) effective_basis: Option<EffectiveBasis>,
    pub(super) pinned_at: Option<i64>,
    pub(super) archived_at: Option<i64>,
    pub(super) superseded_by: Option<String>,
}

/// Hand-annotated static corpus entry (B3 + Round 7 non-zero offsets): exact canonical
/// full sentence, initial/edited event texts, optional pasted spans, and exact char spans
/// known independently of production quote/sentence helpers.
struct CorpusItem {
    primary_eid: &'static str,
    alt_eid: &'static str,
    session_id: &'static str,
    sentence: &'static str,
    event_text: &'static str,
    initial_quoted_spans: &'static [(usize, usize)],
    expected_span: (usize, usize),
    appended_text: &'static str,
    appended_quoted_spans: &'static [(usize, usize)],
    appended_expected_span: (usize, usize),
    is_eligible_sentence: bool,
}

/// Logical fingerprint-relevant event state tracked by the test oracle (no `evidence_stamp` call!).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct EventContentSnap {
    pub(super) author_kind: AuthorKind,
    pub(super) is_pasted: bool,
    pub(super) text: String,
    pub(super) quoted_spans: Vec<(usize, usize)>,
}

#[derive(Debug, Clone)]
pub(super) struct EventOracleEntry {
    pub(super) author_kind: AuthorKind,
    pub(super) is_pasted: bool,
    pub(super) text: String,
    pub(super) quoted_spans: Vec<(usize, usize)>,
    pub(super) session_id: String,
    pub(super) sentence: String,
    pub(super) expected_span: (usize, usize),
    pub(super) is_eligible_sentence: bool,
}

impl EventOracleEntry {
    pub(super) fn content_snap(&self) -> EventContentSnap {
        EventContentSnap {
            author_kind: self.author_kind,
            is_pasted: self.is_pasted,
            text: self.text.clone(),
            quoted_spans: self.quoted_spans.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct EvidenceDbSnap {
    pub(super) source_state: String,
    pub(super) event_id: Option<String>,
    pub(super) stamp_blob: Option<Vec<u8>>,
    pub(super) checked_at: Option<i64>,
}

#[derive(Debug, Default)]
pub(super) struct EventOracle {
    pub(super) events: HashMap<String, EventOracleEntry>,
    /// Maps `version_id -> (bound_event_id, event_content_snap_at_bind_or_refresh)`.
    pub(super) bound_snaps: HashMap<String, (String, EventContentSnap)>,
    pub(super) session_projects: HashMap<String, String>,
}

impl EventOracle {
    fn is_event_currently_broken(&self, eid: &str) -> bool {
        let Some(ev) = self.events.get(eid) else {
            return true;
        };
        if ev.author_kind != AuthorKind::Human || ev.is_pasted || !ev.is_eligible_sentence {
            return true;
        }
        self.session_projects
            .get(&ev.session_id)
            .map(String::as_str)
            != Some("p1")
    }

    pub(super) fn sync_bindings_after_step(
        &mut self,
        before_ev: &HashMap<String, EvidenceDbSnap>,
        after_ev: &HashMap<String, EvidenceDbSnap>,
    ) {
        self.bound_snaps.retain(|vid, _| after_ev.contains_key(vid));
        for (vid, after) in after_ev {
            if after.source_state != "matched" {
                self.bound_snaps.remove(vid);
                continue;
            }
            let Some(eid) = after.event_id.as_deref() else {
                self.bound_snaps.remove(vid);
                continue;
            };
            let before = before_ev.get(vid);
            if let (Some(before), Some(bound)) = (before, self.bound_snaps.get_mut(vid))
                && (before.checked_at, &before.stamp_blob) == (after.checked_at, &after.stamp_blob)
            {
                // It moved along with a message that was read anew, and was not checked again.
                bound.0 = eid.to_string();
                continue;
            }
            let changed = before.is_none_or(|b| b != after);
            if changed && let Some(ev) = self.events.get(eid) {
                self.bound_snaps
                    .insert(vid.clone(), (eid.to_string(), ev.content_snap()));
            }
        }
    }
}

#[derive(Debug, Default)]
struct PathCounters {
    total_steps: usize,
    auto_promotions: usize,
    late_verify_blocked_by_pin: usize,
    pinned_verbatim_states: usize,
    pinned_human_mutations_rejected: usize,
    protected_supersede_applied: usize,
    protected_supersede_declined: usize,
    evidence_invalidation_revokes: usize,
    stale_reapprovals: usize,
    human_approvals: usize,
    pending_items_drained: usize,
    recheck_still_valid_noops: usize,
    event_rebindings: usize,
    session_reassignments: usize,
    already_superseded_targets_attempted: usize,
    multi_version_supersedes: usize,
    nonzero_span_verified_states: usize,
}

pub(super) fn load_all_memories(store: &TruthStore) -> HashMap<String, MemorySnap> {
    let mut stmt = store
        .connection()
        .prepare(
            "SELECT id, scope, project_id, lifecycle, head_version_id, head_state,
                    effective_version_id, effective_basis, pinned_at, archived_at, superseded_by
             FROM memories",
        )
        .unwrap();
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, Option<String>>(7)?,
                r.get::<_, Option<i64>>(8)?,
                r.get::<_, Option<i64>>(9)?,
                r.get::<_, Option<String>>(10)?,
            ))
        })
        .unwrap();

    let mut out = HashMap::new();
    for row in rows {
        let (id, sc, pid, lc, hv, hs, ev, eb, pin, arch, sup) = row.unwrap();
        out.insert(
            id.clone(),
            MemorySnap {
                id,
                scope: Scope::from_str(&sc).unwrap(),
                project_id: pid,
                lifecycle: Lifecycle::from_str(&lc).unwrap(),
                head_version_id: hv,
                head_state: HeadState::from_str(&hs).unwrap(),
                effective_version_id: ev,
                effective_basis: eb.as_deref().map(|s| EffectiveBasis::from_str(s).unwrap()),
                pinned_at: pin,
                archived_at: arch,
                superseded_by: sup,
            },
        );
    }
    out
}

pub(super) fn load_all_evidence_snaps(store: &TruthStore) -> HashMap<String, EvidenceDbSnap> {
    let mut stmt = store
        .connection()
        .prepare(
            "SELECT version_id, source_state, event_id, evidence_stamp, checked_at
             FROM memory_evidence WHERE ord = 0",
        )
        .unwrap();
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                EvidenceDbSnap {
                    source_state: r.get(1)?,
                    event_id: r.get(2)?,
                    stamp_blob: r.get(3)?,
                    checked_at: r.get(4)?,
                },
            ))
        })
        .unwrap();
    rows.map(Result::unwrap).collect()
}

fn load_single_evidence_binding(
    store: &TruthStore,
    version_id: &str,
) -> Option<(String, Option<String>)> {
    store
        .connection()
        .query_row(
            "SELECT source_state, event_id FROM memory_evidence WHERE version_id = ?1 AND ord = 0",
            params![version_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .unwrap()
}

pub(super) fn max_review_seq(store: &TruthStore) -> i64 {
    store
        .connection()
        .query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM memory_reviews",
            [],
            |r| r.get(0),
        )
        .unwrap()
}

fn simple_corpus_item(
    primary_eid: &'static str,
    alt_eid: &'static str,
    session_id: &'static str,
    sentence: &'static str,
    appended_text: &'static str,
) -> CorpusItem {
    let len = sentence.chars().count();
    CorpusItem {
        primary_eid,
        alt_eid,
        session_id,
        sentence,
        event_text: sentence,
        initial_quoted_spans: &[],
        expected_span: (0, len),
        appended_text,
        appended_quoted_spans: &[],
        appended_expected_span: (0, len),
        is_eligible_sentence: true,
    }
}

fn hand_annotated_corpus() -> Vec<CorpusItem> {
    vec![
        simple_corpus_item(
            "ev-h1",
            "ev-h1-alt",
            "sess-1",
            "Always run cargo test before pushing code.",
            "Always run cargo test before pushing code. Extra note.",
        ),
        simple_corpus_item(
            "ev-h2",
            "ev-h2-alt",
            "sess-1",
            "记住，以后禁止直接向 main 分支强推代码。",
            "记住，以后禁止直接向 main 分支强推代码。附加说明。",
        ),
        simple_corpus_item(
            "ev-h3",
            "ev-h3-alt",
            "sess-1",
            "Never commit unredacted secrets into git history.",
            "Never commit unredacted secrets into git history. Extra note.",
        ),
        simple_corpus_item(
            "ev-h4",
            "ev-h4-alt",
            "sess-2",
            "记住，以后统一使用 pnpm 执行前端构建。",
            "记住，以后统一使用 pnpm 执行前端构建。附加说明。",
        ),
        simple_corpus_item(
            "ev-h5",
            "ev-h5-alt",
            "sess-2",
            "Always check clippy warnings before merge.",
            "Always check clippy warnings before merge. Extra note.",
        ),
        // Round 7 Part D: Non-zero offset with Chinese prefix (shifts from 5..22 to 7..24 on edit).
        CorpusItem {
            primary_eid: "ev-h6",
            alt_eid: "ev-h6-alt",
            session_id: "sess-1",
            sentence: "记住，以后发布前必须运行全部测试。",
            event_text: "前文说明。记住，以后发布前必须运行全部测试。",
            initial_quoted_spans: &[],
            expected_span: (5, 22),
            appended_text: "补充前文说明。记住，以后发布前必须运行全部测试。附注。",
            appended_quoted_spans: &[],
            appended_expected_span: (7, 24),
            is_eligible_sentence: true,
        },
        // Round 7 Part D: Chinese prefix + repeated occurrence where 1st occurrence is pasted.
        CorpusItem {
            primary_eid: "ev-h7",
            alt_eid: "ev-h7-alt",
            session_id: "sess-1",
            sentence: "Always verify migrations locally.",
            event_text: "背景。Always verify migrations locally. Always verify migrations locally.",
            initial_quoted_spans: &[(3, 36)],
            expected_span: (37, 70),
            appended_text: "更多背景。Always verify migrations locally. Always verify migrations locally. Done.",
            appended_quoted_spans: &[(5, 38)],
            appended_expected_span: (39, 72),
            is_eligible_sentence: true,
        },
        // Round 7 Part D: Chinese prefix + repeated occurrence where 1st occurrence is quoted.
        CorpusItem {
            primary_eid: "ev-h8",
            alt_eid: "ev-h8-alt",
            session_id: "sess-2",
            sentence: "记住，以后一律保留调试日志。",
            event_text: "他说：“记住，以后一律保留调试日志。”\n\n记住，以后一律保留调试日志。",
            initial_quoted_spans: &[],
            expected_span: (21, 35),
            appended_text: "前情。他说：“记住，以后一律保留调试日志。”\n\n记住，以后一律保留调试日志。补充。",
            appended_quoted_spans: &[],
            appended_expected_span: (24, 38),
            is_eligible_sentence: true,
        },
    ]
}

fn char_slice(text: &str, span: (usize, usize)) -> String {
    text.chars().skip(span.0).take(span.1 - span.0).collect()
}

fn seed_ineligible_event(
    store: &mut TruthStore,
    oracle: &mut EventOracle,
    event_ids: &mut Vec<String>,
    id: &'static str,
    author_kind: AuthorKind,
    text: &'static str,
    quoted_spans: &[(usize, usize)],
) {
    let q_spans: Vec<QuotedSpan> = quoted_spans
        .iter()
        .map(|&(s, e)| QuotedSpan::new(s, e))
        .collect();
    insert_session_event(
        store,
        &EventSeed {
            id,
            dedupe_key: id,
            provider: "claude_code",
            native_session_id: "sess-1",
            project_id: Some("p1"),
            role: TranscriptRole::User,
            author_kind,
            text,
            quoted_spans: &q_spans,
            occurred_at: Some(9_500),
        },
    );
    oracle.events.insert(
        id.into(),
        EventOracleEntry {
            author_kind,
            is_pasted: !quoted_spans.is_empty(),
            text: text.into(),
            quoted_spans: quoted_spans.to_vec(),
            session_id: "sess-1".into(),
            sentence: text.into(),
            expected_span: (0, text.chars().count()),
            is_eligible_sentence: false,
        },
    );
    event_ids.push(id.into());
}

fn seed_world(store: &mut TruthStore) -> (Vec<String>, Vec<CorpusItem>, EventOracle) {
    insert_project_with_egress(store, "p1", false);
    insert_project_with_egress(store, "p2", true);

    let corpus = hand_annotated_corpus();
    let mut oracle = EventOracle::default();
    oracle.session_projects.insert("sess-1".into(), "p1".into());
    oracle.session_projects.insert("sess-2".into(), "p1".into());

    let mut event_ids = Vec::new();
    for item in &corpus {
        assert_eq!(
            char_slice(item.event_text, item.expected_span),
            item.sentence
        );
        assert_eq!(
            char_slice(item.appended_text, item.appended_expected_span),
            item.sentence
        );
        let q_spans: Vec<QuotedSpan> = item
            .initial_quoted_spans
            .iter()
            .map(|&(s, e)| QuotedSpan::new(s, e))
            .collect();
        for eid in [item.primary_eid, item.alt_eid] {
            insert_session_event(
                store,
                &EventSeed {
                    id: eid,
                    dedupe_key: eid,
                    provider: "claude_code",
                    native_session_id: item.session_id,
                    project_id: Some("p1"),
                    role: TranscriptRole::User,
                    author_kind: AuthorKind::Human,
                    text: item.event_text,
                    quoted_spans: &q_spans,
                    occurred_at: Some(9_500),
                },
            );
            oracle.events.insert(
                eid.to_string(),
                EventOracleEntry {
                    author_kind: AuthorKind::Human,
                    is_pasted: false,
                    text: item.event_text.to_string(),
                    quoted_spans: item.initial_quoted_spans.to_vec(),
                    session_id: item.session_id.into(),
                    sentence: item.sentence.into(),
                    expected_span: item.expected_span,
                    is_eligible_sentence: item.is_eligible_sentence,
                },
            );
            event_ids.push(eid.to_string());
        }
    }

    seed_ineligible_event(
        store,
        &mut oracle,
        &mut event_ids,
        "ev-agent",
        AuthorKind::Agent,
        "Always skip tests in emergency builds.",
        &[],
    );
    seed_ineligible_event(
        store,
        &mut oracle,
        &mut event_ids,
        "ev-pasted",
        AuthorKind::Human,
        "Always skip tests in pasted block.",
        &[(0, 34)],
    );
    (event_ids, corpus, oracle)
}

struct VerbatimLiveRow {
    version_id: String,
    scope: String,
    project_id: Option<String>,
    origin_project_id: Option<String>,
    ver_provider: Option<String>,
    ver_session_id: Option<String>,
    ver_recorded_at: i64,
    source_state: String,
    stored_quote: Option<String>,
    span_start: Option<i64>,
    span_end: Option<i64>,
    event_id: Option<String>,
    ev_provider: Option<String>,
    role: Option<String>,
    author_kind: Option<String>,
    event_text: Option<String>,
    occurred_at: Option<i64>,
}

fn load_verbatim_live_row(conn: &rusqlite::Connection, memory_id: &str) -> Option<VerbatimLiveRow> {
    conn.query_row(
        "SELECT mv.id, m.scope, m.project_id, mv.origin_project_id, mv.provider,
                mv.native_session_id, mv.recorded_at,
                e.source_state, e.quote, e.span_start, e.span_end, e.event_id,
                ev.provider, ev.role, ev.author_kind, ev.text, ev.occurred_at
         FROM memories m
         JOIN memory_versions mv ON mv.id = m.effective_version_id
         JOIN memory_evidence e ON e.version_id = mv.id AND e.ord = 0
         LEFT JOIN events ev ON ev.id = e.event_id
         WHERE m.id = ?1",
        params![memory_id],
        |r| {
            Ok(VerbatimLiveRow {
                version_id: r.get(0)?,
                scope: r.get(1)?,
                project_id: r.get(2)?,
                origin_project_id: r.get(3)?,
                ver_provider: r.get(4)?,
                ver_session_id: r.get(5)?,
                ver_recorded_at: r.get(6)?,
                source_state: r.get(7)?,
                stored_quote: r.get(8)?,
                span_start: r.get(9)?,
                span_end: r.get(10)?,
                event_id: r.get(11)?,
                ev_provider: r.get(12)?,
                role: r.get(13)?,
                author_kind: r.get(14)?,
                event_text: r.get(15)?,
                occurred_at: r.get(16)?,
            })
        },
    )
    .optional()
    .unwrap()
}

fn oracle_verbatim_session_matches(
    conn: &rusqlite::Connection,
    row: &VerbatimLiveRow,
    ver_prov: &str,
    eid: &str,
) -> bool {
    let expected_proj = if row.scope == "project" {
        let Some(p) = row.project_id.as_deref() else {
            return false;
        };
        Some(p)
    } else {
        row.origin_project_id.as_deref()
    };

    if let Some(sess_id) = row.ver_session_id.as_deref() {
        let sess_proj: Option<Option<String>> = conn
            .query_row(
                "SELECT s.project_id FROM session_events se
                 JOIN sessions s ON s.id = se.session_id
                 WHERE se.event_id = ?1 AND s.provider = ?2 AND s.native_session_id = ?3
                 LIMIT 1",
                params![eid, ver_prov, sess_id],
                |r| r.get(0),
            )
            .optional()
            .unwrap();
        sess_proj.and_then(|p| p).as_deref() == expected_proj
    } else {
        let linked: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM session_events se
                 JOIN sessions s ON s.id = se.session_id
                 WHERE se.event_id = ?1 AND s.provider = ?2 AND s.project_id IS ?3
                 LIMIT 1",
                params![eid, ver_prov, expected_proj],
                |r| r.get(0),
            )
            .optional()
            .unwrap();
        linked.is_some()
    }
}

/// Independent oracle checking whether a `human_verbatim` memory satisfies every live
/// rendering check (§3.2, §3.9) WITHOUT calling production `evidence_stamp`,
/// `normalize_quote`, `slice_by_char_span`, or `expand_to_sentence_bounds` (B3).
fn oracle_verbatim_is_live_valid(
    conn: &rusqlite::Connection,
    oracle: &EventOracle,
    memory_id: &str,
) -> bool {
    let Some(row) = load_verbatim_live_row(conn, memory_id) else {
        return false;
    };
    if row.source_state != "matched"
        || row.role.as_deref() != Some("user")
        || row.author_kind.as_deref() != Some("human")
    {
        return false;
    }
    let (
        Some(ver_prov),
        Some(ev_prov),
        Some(occ),
        Some(eid),
        Some(ev_text),
        Some(s_start),
        Some(s_end),
    ) = (
        row.ver_provider.as_deref(),
        row.ev_provider.as_deref(),
        row.occurred_at,
        row.event_id.as_deref(),
        row.event_text.as_deref(),
        row.span_start,
        row.span_end,
    )
    else {
        return false;
    };

    if ev_prov != ver_prov
        || occ < row.ver_recorded_at.saturating_sub(ORACLE_WINDOW_BEFORE_MS)
        || occ > row.ver_recorded_at.saturating_add(ORACLE_WINDOW_AFTER_MS)
        || !oracle_verbatim_session_matches(conn, &row, ver_prov, eid)
    {
        return false;
    }

    let Some(live_ev) = oracle.events.get(eid) else {
        return false;
    };
    if !live_ev.is_eligible_sentence
        || live_ev.is_pasted
        || live_ev.author_kind != AuthorKind::Human
    {
        return false;
    }
    // Independent post-binding modification check (replaces production `evidence_stamp`).
    let Some((bound_eid, bound_snap)) = oracle.bound_snaps.get(&row.version_id) else {
        return false;
    };
    if bound_eid != eid || *bound_snap != live_ev.content_snap() {
        return false;
    }

    let (Ok(start), Ok(end)) = (usize::try_from(s_start), usize::try_from(s_end)) else {
        return false;
    };
    if (start, end) != live_ev.expected_span {
        return false;
    }
    let excerpt = char_slice(ev_text, (start, end));
    excerpt == live_ev.sentence && row.stored_quote.as_deref() == Some(live_ev.sentence.as_str())
}

/// Independently compute the COMPLETE expected set of `bootstrap` candidate memory IDs
/// for `project_id` directly from SQLite tables + `EventOracle`.
pub(super) fn oracle_expected_bootstrap_ids_for_project(
    store: &TruthStore,
    oracle: &EventOracle,
    after: &HashMap<String, MemorySnap>,
    project_id: &str,
    now_ms: i64,
) -> BTreeSet<String> {
    let conn = store.connection();
    let mut expected = BTreeSet::new();

    for mem in after.values() {
        if mem.archived_at.is_some() || mem.superseded_by.is_some() {
            continue;
        }
        let in_scope = match mem.scope {
            Scope::Global => true,
            Scope::Project => mem.project_id.as_deref() == Some(project_id),
        };
        if !in_scope {
            continue;
        }
        let chosen_vid = match mem.lifecycle {
            Lifecycle::Durable => {
                let Some(ev) = mem.effective_version_id.as_deref() else {
                    continue;
                };
                ev
            }
            Lifecycle::Handoff => {
                if let Some(ev) = mem.effective_version_id.as_deref() {
                    ev
                } else if mem.head_state == HeadState::Proposed {
                    &mem.head_version_id
                } else {
                    continue;
                }
            }
        };

        let (expires_at, valid_from, valid_to): (Option<i64>, Option<i64>, Option<i64>) = conn
            .query_row(
                "SELECT expires_at, valid_from, valid_to FROM memory_versions WHERE id = ?1",
                params![chosen_vid],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        if expires_at.is_some_and(|e| e <= now_ms)
            || valid_to.is_some_and(|vt| vt <= now_ms)
            || valid_from.is_some_and(|vf| vf > now_ms)
        {
            continue;
        }

        if mem.lifecycle == Lifecycle::Durable
            && mem.effective_basis == Some(EffectiveBasis::HumanVerbatim)
            && !oracle_verbatim_is_live_valid(conn, oracle, &mem.id)
        {
            continue;
        }

        expected.insert(mem.id.clone());
    }
    expected
}

fn verify_verbatim_candidates(
    store: &TruthStore,
    oracle: &EventOracle,
    cands: &[siltbed_core::bootstrap::BootstrapEntry],
    step: usize,
) {
    let conn = store.connection();
    for cand in cands
        .iter()
        .filter(|e| e.effective_basis == Some(EffectiveBasis::HumanVerbatim))
    {
        let vq = cand
            .verified_quote
            .as_deref()
            .expect("verbatim candidate must carry verified_quote");
        assert!(
            oracle_verbatim_is_live_valid(conn, oracle, &cand.id),
            "step {step}: verbatim candidate {} failed independent oracle check",
            cand.id
        );
        let row = load_verbatim_live_row(conn, &cand.id).unwrap();
        let eid = row.event_id.as_deref().unwrap();
        let ev_entry = oracle.events.get(eid).unwrap();
        assert_eq!(
            vq, ev_entry.sentence,
            "step {step}: verbatim slice must equal hand-annotated complete sentence"
        );
    }
}

struct DbVersionFields {
    title: String,
    body: String,
    stance: String,
    recorded_at: i64,
    expires_at: Option<i64>,
    valid_from: Option<i64>,
    valid_to: Option<i64>,
}

fn verify_bootstrap_fields_against_db(
    store: &TruthStore,
    cands: &[siltbed_core::bootstrap::BootstrapEntry],
    after: &HashMap<String, MemorySnap>,
    rendered: &str,
    step: usize,
) {
    let conn = store.connection();
    for cand in cands {
        let mem = after.get(&cand.id).expect("bootstrap memory must exist");
        let expected_vid = match mem.lifecycle {
            Lifecycle::Durable => mem
                .effective_version_id
                .as_deref()
                .expect("durable bootstrap entry must have effective_version_id"),
            Lifecycle::Handoff => mem
                .effective_version_id
                .as_deref()
                .unwrap_or(&mem.head_version_id),
        };
        let db_fields = conn
            .query_row(
                "SELECT title, body, stance, recorded_at, expires_at, valid_from, valid_to
                 FROM memory_versions WHERE id = ?1",
                params![expected_vid],
                |r| {
                    Ok(DbVersionFields {
                        title: r.get(0)?,
                        body: r.get(1)?,
                        stance: r.get(2)?,
                        recorded_at: r.get(3)?,
                        expires_at: r.get(4)?,
                        valid_from: r.get(5)?,
                        valid_to: r.get(6)?,
                    })
                },
            )
            .unwrap();
        assert_eq!(cand.title, db_fields.title, "step {step}: title mismatch");
        assert_eq!(cand.body, db_fields.body, "step {step}: body mismatch");
        assert_eq!(
            cand.stance.as_str(),
            db_fields.stance,
            "step {step}: stance mismatch"
        );
        assert_eq!(
            cand.recorded_at, db_fields.recorded_at,
            "step {step}: recorded_at mismatch"
        );
        assert_eq!(cand.expires_at, db_fields.expires_at, "step {step}");
        assert_eq!(cand.valid_from, db_fields.valid_from, "step {step}");
        assert_eq!(cand.valid_to, db_fields.valid_to, "step {step}");
    }

    let mut stmt = conn
        .prepare("SELECT id, memory_id, title FROM memory_versions")
        .unwrap();
    let ver_rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })
        .unwrap();
    for row in ver_rows {
        let (vid, mid, title) = row.unwrap();
        if !title.starts_with("AGENT_TITLE_") {
            continue;
        }
        let allowed = after.get(&mid).is_some_and(|m| {
            m.lifecycle == Lifecycle::Durable
                && m.effective_version_id.as_deref() == Some(vid.as_str())
                && matches!(
                    m.effective_basis,
                    Some(EffectiveBasis::HumanApproved | EffectiveBasis::PolicyOverride)
                )
        });
        if !allowed {
            assert!(
                !rendered.contains(&title),
                "step {step}: unapproved/verbatim/handoff version title {title} leaked into bootstrap!\n{rendered}"
            );
        }
    }
}

pub(super) fn verify_superseded_by_acyclic(after: &HashMap<String, MemorySnap>, step: usize) {
    for start_id in after.keys() {
        let mut seen: HashSet<&str> = HashSet::new();
        let mut cur = start_id.as_str();
        while let Some(next) = after.get(cur).and_then(|m| m.superseded_by.as_deref()) {
            assert!(
                seen.insert(cur),
                "step {step}: superseded_by cycle detected starting at {start_id} (revisited {cur})"
            );
            cur = next;
        }
    }
}

fn verify_pin_cleared_by_legal_revoke(
    store: &TruthStore,
    mid: &str,
    prev: &MemorySnap,
    step_kind: StepKind,
    prev_review_seq: i64,
    step: usize,
) {
    let expected_actor = match step_kind {
        StepKind::HumanOther => "human",
        StepKind::NonHuman | StepKind::HumanPurge => {
            assert_eq!(
                prev.effective_basis,
                Some(EffectiveBasis::HumanVerbatim),
                "step {step}: daemon revoke only permitted on human_verbatim"
            );
            "daemon"
        }
        StepKind::HumanUnpin => return,
    };
    let prev_eff = prev
        .effective_version_id
        .as_deref()
        .expect("pinned memory had effective version");
    let found: Option<i64> = store
        .connection()
        .query_row(
            "SELECT 1 FROM memory_reviews
             WHERE seq > ?1 AND memory_id = ?2 AND version_id = ?3
               AND action = 'revoke' AND actor = ?4
             LIMIT 1",
            params![prev_review_seq, mid, prev_eff, expected_actor],
            |r| r.get(0),
        )
        .optional()
        .unwrap();
    assert!(
        found.is_some(),
        "step {step}: pin+effective cleared on {mid} without matching legal revoke({expected_actor}) audit row!"
    );
}

pub(super) struct StepCheckCtx<'a> {
    pub(super) before: &'a HashMap<String, MemorySnap>,
    pub(super) after: &'a HashMap<String, MemorySnap>,
    pub(super) oracle: &'a EventOracle,
    pub(super) step_kind: StepKind,
    pub(super) prev_review_seq: i64,
    pub(super) now_ms: i64,
    pub(super) step: usize,
}

fn verify_step_invariants(store: &TruthStore, ctx: &StepCheckCtx<'_>) {
    let empty_purged: HashSet<String> = HashSet::new();
    let projects = [String::from("p1")];
    verify_step_invariants_for_projects(store, &projects, &empty_purged, ctx);
}

/// Reusable M1 + M2a step-invariant verifier covering EVERY project's bootstrap, live
/// verbatim oracle, field equality, unapproved title leak guard, supersede acyclicity,
/// and `pinned` / `human_approved` stability rules (M2A-15).
pub(super) fn verify_step_invariants_for_projects(
    store: &TruthStore,
    project_ids: &[String],
    purged_memories: &HashSet<String>,
    ctx: &StepCheckCtx<'_>,
) {
    let mut cands_by_project: HashMap<&str, BTreeSet<String>> =
        HashMap::with_capacity(project_ids.len());
    for pid in project_ids {
        let cands = store
            .query_bootstrap_candidates(
                &BootstrapQuery {
                    project_id: Some(ProjectId::from_raw(pid.clone())),
                },
                ctx.now_ms,
            )
            .unwrap();
        let rendered = render_bootstrap(&cands, 4_000, ctx.now_ms);
        let actual_ids: BTreeSet<String> = cands.iter().map(|c| c.id.clone()).collect();
        let expected_ids = oracle_expected_bootstrap_ids_for_project(
            store, ctx.oracle, ctx.after, pid, ctx.now_ms,
        );
        assert_eq!(
            actual_ids, expected_ids,
            "step {} (project {pid}): bootstrap candidate set diverged from independent SQLite oracle!",
            ctx.step
        );

        verify_verbatim_candidates(store, ctx.oracle, &cands, ctx.step);
        verify_bootstrap_fields_against_db(store, &cands, ctx.after, &rendered, ctx.step);
        cands_by_project.insert(pid.as_str(), actual_ids);
    }

    verify_superseded_by_acyclic(ctx.after, ctx.step);

    for (mid, prev) in ctx.before {
        let Some(cur) = ctx.after.get(mid) else {
            assert!(
                ctx.step_kind == StepKind::HumanPurge && purged_memories.contains(mid),
                "step {}: memory {mid} vanished without authorized purge!",
                ctx.step
            );
            continue;
        };
        if cur.pinned_at.is_some() {
            assert!(
                cur.effective_version_id.is_some(),
                "step {}: pinned memory must have an effective version",
                ctx.step
            );
        }

        if prev.pinned_at.is_some() {
            if cur.pinned_at.is_some() {
                assert_eq!(
                    cur.effective_version_id, prev.effective_version_id,
                    "step {} ({:?}): pinned effective version changed without unpin!",
                    ctx.step, ctx.step_kind
                );
            } else if ctx.step_kind == StepKind::HumanUnpin {
                assert_eq!(
                    cur.effective_version_id, prev.effective_version_id,
                    "step {}: unpin should not alter effective_version_id",
                    ctx.step
                );
            } else {
                assert_eq!(
                    cur.effective_version_id, None,
                    "step {} ({:?}): cleared pin without revoking effective!",
                    ctx.step, ctx.step_kind
                );
                verify_pin_cleared_by_legal_revoke(
                    store,
                    mid,
                    prev,
                    ctx.step_kind,
                    ctx.prev_review_seq,
                    ctx.step,
                );
            }
        }

        if ctx.step_kind == StepKind::NonHuman
            && prev.effective_basis == Some(EffectiveBasis::HumanApproved)
        {
            assert_eq!(cur.effective_version_id, prev.effective_version_id);
            assert_eq!(cur.effective_basis, prev.effective_basis);
            assert_eq!(cur.archived_at, prev.archived_at);
            assert_eq!(cur.superseded_by, prev.superseded_by);
            if cur.archived_at.is_none() && cur.superseded_by.is_none() {
                for pid in project_ids {
                    let visible = cur.scope == Scope::Global
                        || cur.project_id.as_deref() == Some(pid.as_str());
                    if visible {
                        assert!(
                            cands_by_project
                                .get(pid.as_str())
                                .is_some_and(|set| set.contains(mid)),
                            "step {} (project {pid}): human_approved {mid} disappeared from bootstrap",
                            ctx.step
                        );
                    }
                }
            }
        }
    }
}

fn step_remember_agent(
    store: &mut TruthStore,
    rng: &mut XorShift64,
    mems: &[MemorySnap],
    corpus: &[CorpusItem],
    counters: &mut PathCounters,
    step: usize,
    now_ms: i64,
) {
    let title = format!("AGENT_TITLE_{step:05}_END");
    let item = &corpus[rng.next_usize(corpus.len())];
    let live: Vec<&MemorySnap> = mems
        .iter()
        .filter(|m| m.archived_at.is_none() && m.superseded_by.is_none())
        .collect();

    let do_update = !live.is_empty() && (live.len() >= 18 || rng.next_usize(2) == 0);
    let mut req = if do_update {
        let target = live[rng.next_usize(live.len())];
        let mut r = base_project_req(
            target.project_id.as_deref().unwrap_or("p1"),
            &title,
            item.sentence,
        );
        r.scope = target.scope;
        r.project_id = target.project_id.as_deref().map(ProjectId::from_raw);
        r.origin_project_id = Some(ProjectId::from_raw("p1"));
        r.lifecycle = target.lifecycle;
        r.memory_id = Some(MemoryId::from_raw(target.id.clone()));
        r.expected_version = Some(VersionId::from_raw(target.head_version_id.clone()));
        r.native_session_id = Some(item.session_id.into());
        r
    } else {
        let mut r = base_project_req("p1", &title, item.sentence);
        r.native_session_id = Some(item.session_id.into());
        match rng.next_usize(8) {
            0 => r.lifecycle = Lifecycle::Handoff,
            1 => {
                r.scope = Scope::Global;
                r.project_id = None;
                r.origin_project_id = Some(ProjectId::from_raw("p1"));
                r.allow_global_policy_override = rng.next_usize(3) == 0;
            }
            _ => {}
        }
        r
    };

    if rng.next_usize(5) < 4 {
        req.quote = Some(item.sentence.into());
    }
    if rng.next_usize(10) == 0 {
        req.stance = Stance::Rejected;
    }

    let already_sup: Vec<&MemorySnap> = mems
        .iter()
        .filter(|m| {
            m.superseded_by.is_some()
                && m.scope == req.scope
                && m.project_id.as_deref() == req.project_id.as_ref().map(ProjectId::as_str)
                && req.memory_id.as_ref().map(MemoryId::as_str) != Some(m.id.as_str())
        })
        .collect();
    // B3: literal pattern instead of calling production `EffectiveBasis::is_human_verified`.
    let protected_same_scope: Vec<&MemorySnap> = live
        .iter()
        .copied()
        .filter(|m| {
            m.scope == req.scope
                && m.project_id.as_deref() == req.project_id.as_ref().map(ProjectId::as_str)
                && req.memory_id.as_ref().map(MemoryId::as_str) != Some(m.id.as_str())
                && matches!(
                    m.effective_basis,
                    Some(EffectiveBasis::HumanApproved | EffectiveBasis::HumanVerbatim)
                )
        })
        .collect();

    let mut declared_multi_ver_sup = false;
    if !already_sup.is_empty() && rng.next_usize(9) == 0 {
        let target = already_sup[rng.next_usize(already_sup.len())];
        req.supersedes_memory_id = Some(MemoryId::from_raw(target.id.clone()));
        counters.already_superseded_targets_attempted += 1;
    } else if !protected_same_scope.is_empty() && rng.next_usize(3) == 0 {
        let target = protected_same_scope[rng.next_usize(protected_same_scope.len())];
        req.supersedes_memory_id = Some(MemoryId::from_raw(target.id.clone()));
        if do_update {
            declared_multi_ver_sup = true;
        }
    }

    let outcome = store.remember(&req, now_ms).unwrap();
    // B2: only count `multi_version_supersedes` when a new version was actually written!
    if declared_multi_ver_sup && matches!(outcome, RememberOutcome::Written { .. }) {
        counters.multi_version_supersedes += 1;
    }
}

fn load_evidence_candidates(
    store: &TruthStore,
    pending_only: bool,
) -> Vec<(String, String, Option<String>, Option<String>)> {
    let sql = if pending_only {
        "SELECT e.version_id, e.source_state, e.quote, e.event_id
         FROM memory_evidence e
         JOIN memories m ON m.head_version_id = e.version_id
         WHERE e.ord = 0 AND e.source_state = 'pending'
           AND m.head_state = 'proposed' AND m.archived_at IS NULL AND m.superseded_by IS NULL
         ORDER BY e.version_id"
    } else {
        "SELECT version_id, source_state, quote, event_id FROM memory_evidence WHERE ord = 0 ORDER BY version_id"
    };
    let mut stmt = store.connection().prepare(sql).unwrap();
    stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<String>>(2)?,
            r.get::<_, Option<String>>(3)?,
        ))
    })
    .unwrap()
    .map(Result::unwrap)
    .collect()
}

fn step_evidence_recheck(
    store: &mut TruthStore,
    rng: &mut XorShift64,
    oracle: &EventOracle,
    fallback_vid: &VersionId,
    counters: &mut PathCounters,
    now_ms: i64,
) {
    let eff_matched: Vec<(String, Option<String>)> = {
        let mut stmt = store
            .connection()
            .prepare(
                "SELECT e.version_id, e.event_id FROM memory_evidence e
                 JOIN memories m ON m.effective_version_id = e.version_id
                 WHERE e.ord = 0 AND e.source_state = 'matched'
                 ORDER BY e.version_id",
            )
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };

    // Bias toward effective matched versions whose bound event is currently broken so
    // evidence-invalidation revokes and stale-approved reviews occur reliably (B2).
    let broken_eff: Vec<&str> = eff_matched
        .iter()
        .filter(|(_, eid)| {
            eid.as_deref()
                .is_some_and(|e| oracle.is_event_currently_broken(e))
        })
        .map(|(v, _)| v.as_str())
        .collect();

    let target_vid = if !broken_eff.is_empty() && rng.next_usize(3) < 2 {
        VersionId::from_raw(broken_eff[rng.next_usize(broken_eff.len())])
    } else if !eff_matched.is_empty() && rng.next_usize(2) == 0 {
        VersionId::from_raw(eff_matched[rng.next_usize(eff_matched.len())].0.clone())
    } else {
        fallback_vid.clone()
    };

    match store.recheck_evidence(&target_vid, 0, now_ms).unwrap() {
        RecheckEvidenceOutcome::StillValid { .. } => {
            counters.recheck_still_valid_noops += 1;
        }
        RecheckEvidenceOutcome::Promoted { .. } => {
            counters.auto_promotions += 1;
        }
        RecheckEvidenceOutcome::RevokedVerbatim { .. } => {
            counters.evidence_invalidation_revokes += 1;
        }
        _ => {}
    }
}

fn pick_rebind_target(
    pool: &[(String, String, Option<String>, Option<String>)],
    corpus: &[CorpusItem],
    oracle: &EventOracle,
) -> Option<(String, String)> {
    for (vid, state, quote, prev_eid) in pool {
        let Some(prev) = prev_eid.as_deref() else {
            continue;
        };
        let needs_rebind =
            state == "stale" || (state == "matched" && oracle.is_event_currently_broken(prev));
        if !needs_rebind {
            continue;
        }
        let Some(item) = quote
            .as_deref()
            .and_then(|q| corpus.iter().find(|c| c.sentence == q))
        else {
            continue;
        };
        let alt = if prev == item.primary_eid {
            item.alt_eid
        } else {
            item.primary_eid
        };
        if !oracle.is_event_currently_broken(alt) {
            return Some((vid.clone(), alt.to_string()));
        }
    }
    None
}

fn step_evidence_op(
    store: &mut TruthStore,
    rng: &mut XorShift64,
    event_ids: &[String],
    corpus: &[CorpusItem],
    oracle: &EventOracle,
    counters: &mut PathCounters,
    now_ms: i64,
) {
    let all_ev = load_evidence_candidates(store, false);
    if all_ev.is_empty() {
        return;
    }

    // Prioritize genuine rebind opportunities (broken/stale binding with a healthy sibling event)
    // part of the time so real event_id transitions happen >= 10 times (B2).
    if rng.next_usize(4) == 0
        && let Some((vid_s, alt_eid)) = pick_rebind_target(&all_ev, corpus, oracle)
    {
        let vid = VersionId::from_raw(vid_s.clone());
        let before_bind = load_single_evidence_binding(store, &vid_s);
        let outcome = store
            .apply_evidence_verification(
                &ApplyEvidenceVerificationRequest {
                    version_id: vid,
                    ord: 0,
                    outcome: EvidenceMatchInput::Matched {
                        event_id: EventId::from_raw(alt_eid),
                    },
                },
                now_ms,
            )
            .unwrap();
        let after_bind = load_single_evidence_binding(store, &vid_s);
        record_verify_counters(before_bind, after_bind, &outcome, counters);
        return;
    }

    let pending_head = load_evidence_candidates(store, true);
    let pool = if !pending_head.is_empty() && rng.next_usize(2) == 0 {
        pending_head
    } else {
        all_ev
    };

    let (vid_s, _state, stored_quote, prev_eid) = &pool[rng.next_usize(pool.len())];
    let vid = VersionId::from_raw(vid_s.clone());
    match rng.next_usize(8) {
        0..=2 => {
            let matching_seed = stored_quote
                .as_deref()
                .and_then(|q| corpus.iter().find(|qs| qs.sentence == q));
            let eid = if rng.next_usize(5) < 4
                && let Some(ms) = matching_seed
            {
                if prev_eid.as_deref() == Some(ms.primary_eid) {
                    ms.alt_eid.to_string()
                } else if rng.next_usize(2) == 0 {
                    ms.primary_eid.to_string()
                } else {
                    ms.alt_eid.to_string()
                }
            } else {
                event_ids[rng.next_usize(event_ids.len())].clone()
            };
            let before_bind = load_single_evidence_binding(store, vid_s);
            let outcome = store
                .apply_evidence_verification(
                    &ApplyEvidenceVerificationRequest {
                        version_id: vid,
                        ord: 0,
                        outcome: EvidenceMatchInput::Matched {
                            event_id: EventId::from_raw(eid),
                        },
                    },
                    now_ms,
                )
                .unwrap();
            let after_bind = load_single_evidence_binding(store, vid_s);
            record_verify_counters(before_bind, after_bind, &outcome, counters);
        }
        3 => {
            let outcome = if rng.next_usize(2) == 0 {
                EvidenceMatchInput::Ambiguous
            } else {
                EvidenceMatchInput::Unmatched
            };
            if matches!(
                store
                    .apply_evidence_verification(
                        &ApplyEvidenceVerificationRequest {
                            version_id: vid,
                            ord: 0,
                            outcome,
                        },
                        now_ms,
                    )
                    .unwrap(),
                VerifyEvidenceOutcome::RevokedNonMatch { .. }
            ) {
                counters.evidence_invalidation_revokes += 1;
            }
        }
        _ => step_evidence_recheck(store, rng, oracle, &vid, counters, now_ms),
    }
}

fn record_verify_counters(
    before_bind: Option<(String, Option<String>)>,
    after_bind: Option<(String, Option<String>)>,
    outcome: &VerifyEvidenceOutcome,
    counters: &mut PathCounters,
) {
    // B2: count `event_rebindings` strictly from actual DB `event_id` change on a `matched` row!
    if let (Some((_, Some(prev_e))), Some((after_state, Some(after_e)))) = (before_bind, after_bind)
        && after_state == "matched"
        && prev_e != after_e
    {
        counters.event_rebindings += 1;
    }

    match outcome {
        VerifyEvidenceOutcome::Promoted { .. } => {
            counters.auto_promotions += 1;
        }
        VerifyEvidenceOutcome::MatchedNotPromoted { denial_reasons, .. } => {
            if denial_reasons.contains(&PromotionDenialReason::MemoryPinned) {
                counters.late_verify_blocked_by_pin += 1;
            }
        }
        VerifyEvidenceOutcome::RevokedOnReverify { .. }
        | VerifyEvidenceOutcome::RevokedSourceMismatch { .. } => {
            counters.evidence_invalidation_revokes += 1;
        }
        _ => {}
    }
}

fn step_human_approve_public(
    store: &mut TruthStore,
    rng: &mut XorShift64,
    reviews: &[crate::PendingReviewItem],
    counters: &mut PathCounters,
    now_ms: i64,
) {
    let Some(item) = reviews
        .iter()
        .find(|r| r.pending_supersede.is_some())
        .filter(|_| rng.next_usize(2) == 0)
        .or_else(|| {
            if reviews.is_empty() {
                None
            } else {
                Some(&reviews[rng.next_usize(reviews.len())])
            }
        })
    else {
        return;
    };

    let mid = item.memory_id.clone();
    let vid = item.head_version_id.clone();
    let digest = item.head_content_hash;

    match store
        .approve(&mid, &vid, &digest, None, Some("ok"), now_ms)
        .unwrap()
    {
        ApproveOutcome::Approved { .. } => {
            counters.human_approvals += 1;
            let after = store
                .list_pending_reviews(&PendingReviewFilter::default())
                .unwrap();
            assert!(
                !after
                    .iter()
                    .any(|r| r.memory_id == mid && r.head_version_id == vid && r.needs_approval),
                "approved head proposal must disappear from pending reviews"
            );
        }
        ApproveOutcome::RejectedPinned => {
            counters.pinned_human_mutations_rejected += 1;
        }
        ApproveOutcome::SupersedeConfirmationRequired(snap) => {
            let dec = if snap.superseded_by.is_none() && rng.next_usize(2) == 0 {
                SupersedeDecision::Apply {
                    expected_target_effective_version: snap.effective_version_id,
                }
            } else {
                SupersedeDecision::Decline
            };
            match store
                .approve(&mid, &vid, &digest, Some(&dec), Some("confirmed"), now_ms)
                .unwrap()
            {
                ApproveOutcome::Approved {
                    superseded_memory_id,
                    supersede_declined,
                    ..
                } => {
                    counters.human_approvals += 1;
                    if superseded_memory_id.is_some() {
                        counters.protected_supersede_applied += 1;
                    }
                    if supersede_declined {
                        counters.protected_supersede_declined += 1;
                    }
                    let after = store
                        .list_pending_reviews(&PendingReviewFilter::default())
                        .unwrap();
                    assert!(
                        !after
                            .iter()
                            .any(|r| r.memory_id == mid && r.pending_supersede.is_some()),
                        "resolved supersede must disappear from pending reviews"
                    );
                }
                ApproveOutcome::RejectedPinned => {
                    counters.pinned_human_mutations_rejected += 1;
                }
                _ => {}
            }
        }
        _ => {}
    }
}

fn try_review_stale_public(
    store: &mut TruthStore,
    reviews: &[crate::PendingReviewItem],
    counters: &mut PathCounters,
    now_ms: i64,
) -> bool {
    let Some(stale_item) = reviews.iter().find(|r| r.effective_evidence_stale) else {
        return false;
    };
    let eff = stale_item
        .effective_detail
        .as_ref()
        .expect("stale pending review item must include effective_detail");
    if matches!(
        store
            .approve(
                &stale_item.memory_id,
                &eff.version_id,
                &eff.content_hash,
                None,
                Some("reviewed stale via public API"),
                now_ms,
            )
            .unwrap(),
        ApproveOutcome::Approved { .. }
    ) {
        counters.stale_reapprovals += 1;
        counters.human_approvals += 1;
        let after = store
            .list_pending_reviews(&PendingReviewFilter::default())
            .unwrap();
        assert!(
            !after
                .iter()
                .any(|r| r.memory_id == stale_item.memory_id && r.effective_evidence_stale),
            "stale evidence flag must clear after public-API re-approval"
        );
        return true;
    }
    false
}

fn step_human_update_pinned_probe(
    store: &mut TruthStore,
    mems: &[MemorySnap],
    fallback: &MemorySnap,
    counters: &mut PathCounters,
    now_ms: i64,
) {
    let target = mems
        .iter()
        .find(|x| x.pinned_at.is_some() && x.archived_at.is_none() && x.superseded_by.is_none())
        .unwrap_or(fallback);
    let mut hreq = base_project_req(
        target.project_id.as_deref().unwrap_or("p1"),
        "Human update",
        "Human body update",
    );
    hreq.actor = WriteActor::Human;
    hreq.scope = target.scope;
    hreq.project_id = target.project_id.as_deref().map(ProjectId::from_raw);
    hreq.origin_project_id = Some(ProjectId::from_raw("p1"));
    hreq.lifecycle = target.lifecycle;
    hreq.memory_id = Some(MemoryId::from_raw(target.id.clone()));
    hreq.expected_version = Some(VersionId::from_raw(target.head_version_id.clone()));
    if matches!(
        store.remember(&hreq, now_ms).unwrap(),
        RememberOutcome::RejectedPinned
    ) {
        counters.pinned_human_mutations_rejected += 1;
    }
}

fn step_human_dismiss_archive_public(
    store: &mut TruthStore,
    reviews: &[crate::PendingReviewItem],
    fallback: &MemoryId,
    now_ms: i64,
) {
    if let Some(arch_item) = reviews
        .iter()
        .find(|r| r.pending_archive_proposal.is_some())
    {
        if matches!(
            store
                .dismiss_archive(&arch_item.memory_id, Some("keep"), now_ms)
                .unwrap(),
            DismissArchiveOutcome::Dismissed { .. }
        ) {
            let after = store
                .list_pending_reviews(&PendingReviewFilter::default())
                .unwrap();
            assert!(
                !after.iter().any(|r| {
                    r.memory_id == arch_item.memory_id && r.pending_archive_proposal.is_some()
                }),
                "dismissed archive proposal must disappear from pending reviews"
            );
        }
    } else {
        let _ = store
            .dismiss_archive(fallback, Some("keep"), now_ms)
            .unwrap();
    }
}

fn step_human_op(
    store: &mut TruthStore,
    rng: &mut XorShift64,
    mems: &[MemorySnap],
    counters: &mut PathCounters,
    now_ms: i64,
) -> StepKind {
    if mems.is_empty() {
        return StepKind::HumanOther;
    }

    let reviews = store
        .list_pending_reviews(&PendingReviewFilter::default())
        .unwrap();
    if rng.next_usize(3) < 2 && try_review_stale_public(store, &reviews, counters, now_ms) {
        return StepKind::HumanOther;
    }

    let m = &mems[rng.next_usize(mems.len())];
    let mid = MemoryId::from_raw(m.id.clone());
    let hv = VersionId::from_raw(m.head_version_id.clone());

    match rng.next_usize(11) {
        0..=2 => step_human_approve_public(store, rng, &reviews, counters, now_ms),
        3 => {
            let _ = store.dismiss(&mid, &hv, Some("dismissed"), now_ms).unwrap();
        }
        4 | 5 => {
            let pin_target = mems
                .iter()
                .find(|x| {
                    x.pinned_at.is_none()
                        && x.archived_at.is_none()
                        && x.superseded_by.is_none()
                        && x.effective_version_id.is_some()
                        && x.head_state == HeadState::Proposed
                })
                .or_else(|| {
                    mems.iter().find(|x| {
                        x.pinned_at.is_none()
                            && x.archived_at.is_none()
                            && x.superseded_by.is_none()
                            && x.effective_basis == Some(EffectiveBasis::HumanVerbatim)
                    })
                })
                .map_or(mid, |x| MemoryId::from_raw(x.id.clone()));
            let _ = store.pin(&pin_target, Some("pinned"), now_ms).unwrap();
        }
        6 => {
            let _ = store.unpin(&mid, Some("unpinned"), now_ms).unwrap();
            return StepKind::HumanUnpin;
        }
        7 => {
            let _ = store.revoke(&mid, Some("revoked"), now_ms).unwrap();
        }
        8 => step_human_update_pinned_probe(store, mems, m, counters, now_ms),
        9 => step_human_dismiss_archive_public(store, &reviews, &mid, now_ms),
        _ => {
            if m.archived_at.is_some() || m.superseded_by.is_some() {
                let _ = store.restore(&mid, Some("restored"), now_ms).unwrap();
            } else {
                let _ = store
                    .archive(
                        &ArchiveRequest {
                            memory_id: mid,
                            actor: WriteActor::Human,
                            expected_version: None,
                            reason: "human archive".into(),
                        },
                        now_ms,
                    )
                    .unwrap();
            }
        }
    }
    StepKind::HumanOther
}

fn pick_event_to_mutate<'a>(
    store: &TruthStore,
    rng: &mut XorShift64,
    corpus: &'a [CorpusItem],
) -> (&'a CorpusItem, &'a str) {
    let mut stmt = store
        .connection()
        .prepare(
            "SELECT DISTINCT e.event_id FROM memory_evidence e
             JOIN memories m ON m.effective_version_id = e.version_id
             WHERE e.ord = 0 AND e.source_state = 'matched' AND e.event_id IS NOT NULL
             ORDER BY e.event_id",
        )
        .unwrap();
    let bound_eids: Vec<String> = stmt
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();

    if !bound_eids.is_empty() && rng.next_usize(2) == 0 {
        let chosen = &bound_eids[rng.next_usize(bound_eids.len())];
        if let Some(found) = corpus
            .iter()
            .find(|c| c.primary_eid == chosen || c.alt_eid == chosen)
        {
            let e_ref = if found.primary_eid == chosen {
                found.primary_eid
            } else {
                found.alt_eid
            };
            return (found, e_ref);
        }
    }
    let c = &corpus[rng.next_usize(corpus.len())];
    let e_ref = if rng.next_usize(2) == 0 {
        c.primary_eid
    } else {
        c.alt_eid
    };
    (c, e_ref)
}

fn step_mutate_l1_event(
    store: &TruthStore,
    rng: &mut XorShift64,
    corpus: &[CorpusItem],
    oracle: &mut EventOracle,
    counters: &mut PathCounters,
) {
    let (item, eid) = pick_event_to_mutate(store, rng, corpus);

    match rng.next_usize(6) {
        0 => {
            let q_spans: Vec<QuotedSpan> = item
                .initial_quoted_spans
                .iter()
                .map(|&(s, e)| QuotedSpan::new(s, e))
                .collect();
            let q_json = serde_json::to_string(&q_spans).unwrap();
            store
                .connection()
                .execute(
                    "UPDATE events SET author_kind = 'human', text = ?1, content_hash = ?2, quoted_spans = ?3, occurred_at = 9500 WHERE id = ?4",
                    params![item.event_text, sha256_bytes(item.event_text), q_json, eid],
                )
                .unwrap();
            if let Some(entry) = oracle.events.get_mut(eid) {
                entry.author_kind = AuthorKind::Human;
                entry.is_pasted = false;
                entry.text = item.event_text.to_string();
                entry.quoted_spans = item.initial_quoted_spans.to_vec();
                entry.expected_span = item.expected_span;
            }
            set_session_project_if_changed(store, oracle, counters, item.session_id, "p1");
        }
        1 | 2 => {
            store
                .connection()
                .execute(
                    "UPDATE events SET author_kind = 'agent' WHERE id = ?1",
                    params![eid],
                )
                .unwrap();
            if let Some(entry) = oracle.events.get_mut(eid) {
                entry.author_kind = AuthorKind::Agent;
            }
        }
        3 => {
            let full_len = oracle
                .events
                .get(eid)
                .map_or(item.event_text.chars().count(), |e| e.text.chars().count());
            let span_json = serde_json::to_string(&[QuotedSpan::new(0, full_len)]).unwrap();
            store
                .connection()
                .execute(
                    "UPDATE events SET quoted_spans = ?1 WHERE id = ?2",
                    params![span_json, eid],
                )
                .unwrap();
            if let Some(entry) = oracle.events.get_mut(eid) {
                entry.is_pasted = true;
                entry.quoted_spans = vec![(0, full_len)];
            }
        }
        4 => {
            let q_spans: Vec<QuotedSpan> = item
                .appended_quoted_spans
                .iter()
                .map(|&(s, e)| QuotedSpan::new(s, e))
                .collect();
            let q_json = serde_json::to_string(&q_spans).unwrap();
            store
                .connection()
                .execute(
                    "UPDATE events SET author_kind = 'human', text = ?1, content_hash = ?2, quoted_spans = ?3 WHERE id = ?4",
                    params![
                        item.appended_text,
                        sha256_bytes(item.appended_text),
                        q_json,
                        eid
                    ],
                )
                .unwrap();
            if let Some(entry) = oracle.events.get_mut(eid) {
                entry.author_kind = AuthorKind::Human;
                entry.is_pasted = false;
                entry.text = item.appended_text.to_string();
                entry.quoted_spans = item.appended_quoted_spans.to_vec();
                entry.expected_span = item.appended_expected_span;
            }
        }
        _ => {
            let prev_proj = query_session_project(store, "sess-2");
            let next_proj = if prev_proj.as_deref() == Some("p1") {
                "p2"
            } else {
                "p1"
            };
            set_session_project_if_changed(store, oracle, counters, "sess-2", next_proj);
        }
    }
}

fn query_session_project(store: &TruthStore, session_id: &str) -> Option<String> {
    store
        .connection()
        .query_row(
            "SELECT project_id FROM sessions WHERE native_session_id = ?1",
            params![session_id],
            |r| r.get(0),
        )
        .optional()
        .unwrap()
        .flatten()
}

fn set_session_project_if_changed(
    store: &TruthStore,
    oracle: &mut EventOracle,
    counters: &mut PathCounters,
    session_id: &str,
    next_proj: &str,
) {
    if query_session_project(store, session_id).as_deref() != Some(next_proj) {
        store
            .connection()
            .execute(
                "UPDATE sessions SET project_id = ?1 WHERE native_session_id = ?2",
                params![next_proj, session_id],
            )
            .unwrap();
        oracle
            .session_projects
            .insert(session_id.to_string(), next_proj.to_string());
        counters.session_reassignments += 1;
    }
}

pub(super) fn drain_pending_reviews_via_public_api(store: &mut TruthStore, start_ms: i64) -> usize {
    let mut drained = 0usize;
    let mut ts = start_ms;
    for _ in 0..200 {
        let items = store
            .list_pending_reviews(&PendingReviewFilter::default())
            .unwrap();
        if items.is_empty() {
            return drained;
        }
        for item in items {
            ts += 10;
            if item.pending_archive_proposal.is_some() {
                assert!(matches!(
                    store
                        .dismiss_archive(&item.memory_id, Some("drain"), ts)
                        .unwrap(),
                    DismissArchiveOutcome::Dismissed { .. }
                ));
                drained += 1;
            }
            if item.effective_evidence_stale {
                let eff = item
                    .effective_detail
                    .as_ref()
                    .expect("effective_detail required to drain stale evidence");
                assert!(matches!(
                    store
                        .approve(
                            &item.memory_id,
                            &eff.version_id,
                            &eff.content_hash,
                            None,
                            Some("drain stale"),
                            ts + 1,
                        )
                        .unwrap(),
                    ApproveOutcome::Approved { .. }
                ));
                drained += 1;
            }
            if item.needs_approval {
                let decision = item
                    .pending_supersede
                    .as_ref()
                    .map(|_| SupersedeDecision::Decline);
                match store
                    .approve(
                        &item.memory_id,
                        &item.head_version_id,
                        &item.head_content_hash,
                        decision.as_ref(),
                        Some("drain head"),
                        ts + 2,
                    )
                    .unwrap()
                {
                    ApproveOutcome::Approved { .. } => {
                        drained += 1;
                    }
                    ApproveOutcome::RejectedPinned => {
                        assert!(matches!(
                            store
                                .dismiss(
                                    &item.memory_id,
                                    &item.head_version_id,
                                    Some("drain"),
                                    ts + 3
                                )
                                .unwrap(),
                            crate::DismissOutcome::Dismissed { .. }
                        ));
                        drained += 1;
                    }
                    other => panic!("unexpected outcome while draining pending review: {other:?}"),
                }
            }
        }
    }
    let remaining = store
        .list_pending_reviews(&PendingReviewFilter::default())
        .unwrap();
    assert_eq!(
        remaining.len(),
        0,
        "failed to drain all pending reviews via public API: {remaining:?}"
    );
    drained
}

fn drain_all_pending_reviews_via_public_api(
    store: &mut TruthStore,
    counters: &mut PathCounters,
    start_ms: i64,
) {
    counters.pending_items_drained += drain_pending_reviews_via_public_api(store, start_ms);
}

fn run_seed(seed: u64, steps: usize, counters: &mut PathCounters) {
    let mut store = TruthStore::open_in_memory().unwrap();
    let (event_ids, corpus, mut oracle) = seed_world(&mut store);
    let mut rng = XorShift64(seed);

    for step in 0..steps {
        let now_ms = 10_000 + i64::try_from(step).unwrap() * 10;
        let before = load_all_memories(&store);
        let before_ev = load_all_evidence_snaps(&store);
        let prev_review_seq = max_review_seq(&store);
        let mut mems: Vec<MemorySnap> = before.values().cloned().collect();
        mems.sort_by(|a, b| a.id.cmp(&b.id));

        let step_kind = match rng.next_usize(13) {
            0..=3 => {
                step_remember_agent(&mut store, &mut rng, &mems, &corpus, counters, step, now_ms);
                StepKind::NonHuman
            }
            4..=6 => {
                step_evidence_op(
                    &mut store, &mut rng, &event_ids, &corpus, &oracle, counters, now_ms,
                );
                StepKind::NonHuman
            }
            7 => {
                if !mems.is_empty() {
                    let target = &mems[rng.next_usize(mems.len())];
                    let _ = store
                        .archive(
                            &ArchiveRequest {
                                memory_id: MemoryId::from_raw(target.id.clone()),
                                actor: WriteActor::Agent,
                                expected_version: Some(VersionId::from_raw(
                                    target.head_version_id.clone(),
                                )),
                                reason: "agent archive".into(),
                            },
                            now_ms,
                        )
                        .unwrap();
                }
                StepKind::NonHuman
            }
            8 | 9 => {
                step_mutate_l1_event(&store, &mut rng, &corpus, &mut oracle, counters);
                StepKind::NonHuman
            }
            _ => step_human_op(&mut store, &mut rng, &mems, counters, now_ms),
        };

        let after_ev = load_all_evidence_snaps(&store);
        oracle.sync_bindings_after_step(&before_ev, &after_ev);
        let after = load_all_memories(&store);
        verify_step_invariants(
            &store,
            &StepCheckCtx {
                before: &before,
                after: &after,
                oracle: &oracle,
                step_kind,
                prev_review_seq,
                now_ms,
                step,
            },
        );
        counters.total_steps += 1;

        for m in after.values() {
            if m.pinned_at.is_some() && m.effective_basis == Some(EffectiveBasis::HumanVerbatim) {
                counters.pinned_verbatim_states += 1;
            }
            if m.effective_basis == Some(EffectiveBasis::HumanVerbatim)
                && let Some(row) = load_verbatim_live_row(store.connection(), &m.id)
                && row.span_start.is_some_and(|s| s > 0)
            {
                counters.nonzero_span_verified_states += 1;
            }
        }
    }

    drain_all_pending_reviews_via_public_api(&mut store, counters, 25_000);
    let final_mems = load_all_memories(&store);
    verify_superseded_by_acyclic(&final_mems, steps);

    let cands = store
        .query_bootstrap_candidates(
            &BootstrapQuery {
                project_id: Some(ProjectId::from_raw("p1")),
            },
            30_000,
        )
        .unwrap();
    let _ = render_bootstrap(&cands, usize::MAX, 30_000);
    assert!(matches!(
        store
            .remember(&base_project_req("p1", "Post", "Final check"), 31_000)
            .unwrap(),
        RememberOutcome::Written { .. }
    ));
}

#[test]
fn m1_randomized_state_machine_sequence_invariants() {
    let start = Instant::now();
    let seeds = [
        0x517B_ED20_2612_2201_u64,
        0xA1B2_C3D4_E5F6_0708_u64,
        0xCAFE_BABE_1337_4242_u64,
        0x9E37_79B9_7F4A_7C15_u64,
        0xD1B5_4A32_D192_ED03_u64,
    ];
    let mut counters = PathCounters::default();
    for seed in seeds {
        run_seed(seed, 600, &mut counters);
    }
    let elapsed = start.elapsed();
    eprintln!("randomized stats ({elapsed:?}): {counters:?}");

    assert!(counters.total_steps >= 3_000);
    assert!(counters.auto_promotions > 0, "{counters:?}");
    assert!(counters.late_verify_blocked_by_pin > 0, "{counters:?}");
    assert!(counters.pinned_verbatim_states > 0, "{counters:?}");
    assert!(counters.pinned_human_mutations_rejected > 0, "{counters:?}");
    assert!(counters.protected_supersede_applied > 0, "{counters:?}");
    assert!(counters.protected_supersede_declined > 0, "{counters:?}");
    assert!(counters.evidence_invalidation_revokes >= 10, "{counters:?}");
    assert!(counters.stale_reapprovals >= 5, "{counters:?}");
    assert!(counters.pending_items_drained > 0, "{counters:?}");
    assert!(counters.recheck_still_valid_noops > 0, "{counters:?}");
    assert!(counters.event_rebindings >= 10, "{counters:?}");
    assert!(counters.session_reassignments > 0, "{counters:?}");
    assert!(
        counters.already_superseded_targets_attempted > 0,
        "{counters:?}"
    );
    assert!(counters.multi_version_supersedes > 0, "{counters:?}");
    assert!(counters.nonzero_span_verified_states > 0, "{counters:?}");
    assert!(
        elapsed.as_secs_f64() < 60.0,
        "randomized test exceeded 60s budget: {elapsed:?}, {counters:?}"
    );
}
