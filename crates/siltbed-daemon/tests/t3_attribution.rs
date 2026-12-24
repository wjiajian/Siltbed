//! End-to-end T3 attribution + `TruthStore::ingest_batch` tests covering verdict revocation
//! across parser versions and moved T3 threads (§3.8, §3.9, §3.12).

use std::fs;
use std::path::Path;

use serde_json::json;
use siltbed_adapters::t3::attribute;
use siltbed_adapters::{ClaudeAdapter, ParseLimits, SourceState, TranscriptAdapter, VendorHomes};
use siltbed_core::ids::{ProjectId, VersionId};
use siltbed_core::ingest::{
    EventReading, NormalizedEvent, SourceCursor, derive_event_id, event_content_hash,
};
use siltbed_core::model::{
    AuthorKind, Category, EffectiveBasis, Lifecycle, OriginKind, QuotedSpan, Scope, Stance,
    TranscriptRole,
};
use siltbed_core::paths::SiltbedPaths;
use siltbed_core::recall::{RecallLayer, RecallProjectFilter};
use siltbed_core::t3::T3Message;
use siltbed_core::trust::WriteActor;
use siltbed_store::{
    BootstrapQuery, EnsureProjectOutcome, IndexStore, IngestBatch, IngestOutcome, IngestReport,
    ProjectIdentity, RecallHitItem, RecallOutcome, RecallRequest, RememberOutcome, RememberRequest,
    SessionInput, TruthStore, VerifyBatchReport, VerifyScope, recall,
};
use tempfile::TempDir;

const PHRASE: &str = "Always run unit tests before committing.";

type EventSnapshotRow = (String, AuthorKind, Option<i64>, String);

struct StoreEnv {
    _dir: TempDir,
    provider: String,
    session_id: String,
    truth: TruthStore,
    index: IndexStore,
    project_id: ProjectId,
}

impl StoreEnv {
    fn new(provider: &str, session_id: &str, now_ms: i64) -> Self {
        let dir = TempDir::new().unwrap();
        let paths = SiltbedPaths::from_root(dir.path());
        let mut truth = TruthStore::open_or_init(&paths).unwrap();
        let identity = truth.identity().unwrap();
        let (index, _) = IndexStore::open(&paths, &identity).unwrap();
        let EnsureProjectOutcome::Resolved(report) = truth
            .ensure_project(
                &ProjectIdentity {
                    cwd: Some("/work/siltbed-test".into()),
                    ..ProjectIdentity::default()
                },
                now_ms,
            )
            .unwrap()
        else {
            panic!("expected project to resolve");
        };
        Self {
            _dir: dir,
            provider: provider.into(),
            session_id: session_id.into(),
            truth,
            index,
            project_id: report.project_id,
        }
    }

    fn ingest(
        &mut self,
        locator: &str,
        expected_cursor: Option<SourceCursor>,
        next_cursor: SourceCursor,
        events: Vec<NormalizedEvent>,
        now_ms: i64,
    ) -> IngestReport {
        let parser_version = events.first().map_or(1, |ev| ev.parser_version);
        let batch = IngestBatch {
            provider: self.provider.clone(),
            locator: locator.into(),
            expected_cursor,
            next_cursor,
            fingerprint: None,
            parser_version,
            sessions: vec![SessionInput {
                native_session_id: self.session_id.clone(),
                project_id: Some(self.project_id.clone()),
                parent_native_session_id: None,
                title: None,
                cwd: Some("/work/siltbed-test".into()),
                vendor_meta: None,
                started_at: None,
                last_event_at: None,
            }],
            events,
            issues: Vec::new(),
        };
        match self.truth.ingest_batch(&batch, now_ms).unwrap() {
            IngestOutcome::Applied(report) => report,
            other => panic!("unexpected ingest outcome: {other:?}"),
        }
    }

    fn remember_phrase(&mut self, recorded_at: i64) -> VersionId {
        let req = RememberRequest {
            actor: WriteActor::Agent,
            scope: Scope::Project,
            project_id: Some(self.project_id.clone()),
            origin_project_id: Some(self.project_id.clone()),
            lifecycle: Lifecycle::Durable,
            topic_key: Some("testing-policy".into()),
            memory_id: None,
            expected_version: None,
            supersedes_memory_id: None,
            supersede_decision: None,
            category: Category::Workflow,
            stance: Stance::Affirmed,
            title: "Run unit tests".into(),
            body: PHRASE.into(),
            reason: "User stated workflow rule".into(),
            quote: Some(PHRASE.into()),
            refs: Vec::new(),
            provider: Some(self.provider.clone()),
            native_session_id: Some(self.session_id.clone()),
            git_branch: None,
            confidence: 0.9,
            valid_from: None,
            valid_to: None,
            expires_at: None,
            idempotency_key: None,
            allow_global_policy_override: false,
        };
        match self.truth.remember(&req, recorded_at).unwrap() {
            RememberOutcome::Written { state, .. } => state.version_id,
            other => panic!("unexpected remember outcome: {other:?}"),
        }
    }

    fn verify(&mut self, scope: &VerifyScope, now_ms: i64) -> VerifyBatchReport {
        self.truth.verify_evidence(scope, None, now_ms, 10).unwrap()
    }

    fn bootstrap_bases(&self, now_ms: i64) -> Vec<EffectiveBasis> {
        let query = BootstrapQuery {
            project_id: Some(self.project_id.clone()),
        };
        self.truth
            .query_bootstrap_candidates(&query, now_ms)
            .unwrap()
            .into_iter()
            .filter_map(|entry| entry.effective_basis)
            .collect()
    }

    /// Enumerate all transcript events through the public `recall` API, returning
    /// `(event_id, author_kind, occurred_at, snippet_text)` ordered by `(occurred_at, event_id)`.
    fn transcript_snapshot(&mut self, now_ms: i64) -> Vec<EventSnapshotRow> {
        self.index.catch_up(&self.truth).unwrap();
        let req = RecallRequest {
            queries: Vec::new(),
            layer: RecallLayer::Transcripts,
            projects: RecallProjectFilter::Only(self.project_id.clone()),
            limit: 50,
            ..RecallRequest::default()
        };
        let RecallOutcome::Ok(result) = recall(&self.truth, &self.index, &req, now_ms).unwrap()
        else {
            panic!("expected valid recall");
        };
        let mut out: Vec<_> = result
            .hits
            .into_iter()
            .map(|hit| match hit.item {
                RecallHitItem::Event(ev) => (
                    ev.event_id.as_str().to_string(),
                    ev.author_kind,
                    ev.occurred_at,
                    ev.snippet.text,
                ),
                RecallHitItem::Memory(_) => panic!("unexpected memory hit in transcript layer"),
            })
            .collect();
        out.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.0.cmp(&b.0)));
        out
    }
}

fn cursor(byte_offset: u64) -> SourceCursor {
    SourceCursor {
        byte_offset,
        item: 0,
    }
}

fn expected_event_id(
    ev: &NormalizedEvent,
    author_kind: AuthorKind,
    origin_kind: OriginKind,
    author_basis: &str,
    t3_quoted_spans: &[QuotedSpan],
) -> String {
    let content_hash = event_content_hash(ev.role, &ev.text, &ev.actions);
    let quoted_json = serde_json::to_string(&ev.quoted_spans).unwrap();
    let t3_json = serde_json::to_string(t3_quoted_spans).unwrap();
    let meta_json = serde_json::to_string(&ev.vendor_meta).unwrap();
    derive_event_id(&EventReading {
        provider: &ev.provider,
        dedupe_key: &ev.dedupe_key,
        native_event_id: ev.native_event_id.as_deref(),
        content_hash: &content_hash,
        author_kind,
        origin_kind,
        author_basis,
        quoted_spans: &quoted_json,
        t3_quoted_spans: &t3_json,
        vendor_meta: &meta_json,
        occurred_at: ev.occurred_at,
    })
    .as_str()
    .to_string()
}

fn expected_row(
    ev: &NormalizedEvent,
    author_kind: AuthorKind,
    origin_kind: OriginKind,
    author_basis: &str,
    t3_quoted_spans: &[QuotedSpan],
) -> EventSnapshotRow {
    (
        expected_event_id(ev, author_kind, origin_kind, author_basis, t3_quoted_spans),
        author_kind,
        ev.occurred_at,
        ev.text.clone(),
    )
}

fn make_codex_prompt(
    dedupe_key: &str,
    ordinal: i64,
    parser_version: i64,
    occurred_at: i64,
    client_id: Option<&str>,
) -> NormalizedEvent {
    let vendor_meta = match client_id {
        Some(id) => json!({ "client_id": id }),
        None => json!({}),
    };
    NormalizedEvent {
        provider: "codex".into(),
        native_session_id: "sess-case-a".into(),
        dedupe_key: dedupe_key.into(),
        native_event_id: None,
        ordinal,
        inherited: false,
        role: TranscriptRole::User,
        author_kind: AuthorKind::Unknown,
        author_basis: "t3_unattributed".into(),
        author_rule_version: 1,
        origin_kind: OriginKind::Unknown,
        text: PHRASE.into(),
        quoted_spans: Vec::new(),
        t3_quoted_spans: Vec::new(),
        actions: Vec::new(),
        vendor_meta,
        parser_version,
        occurred_at: Some(occurred_at),
    }
}

fn t3_msg(
    id: &str,
    created_by: &str,
    creation_source: &str,
    text: &str,
    created_at: i64,
) -> T3Message {
    T3Message {
        message_id: id.into(),
        created_by: created_by.into(),
        creation_source: creation_source.into(),
        is_notification: false,
        text: Some(text.into()),
        created_at: Some(created_at),
    }
}

fn run_case_a_one_shot(
    k1_v1: &NormalizedEvent,
    k1_v2: &NormalizedEvent,
    k2_v2: &NormalizedEvent,
    h: &T3Message,
    base_ts: i64,
    later_ts: i64,
) -> Vec<EventSnapshotRow> {
    let mut one_shot = StoreEnv::new("codex", "sess-case-a", base_ts);
    one_shot.ingest(
        "/src-v1",
        None,
        cursor(10),
        vec![k1_v1.clone()],
        base_ts + 1_000,
    );
    one_shot.ingest(
        "/src-v2",
        None,
        cursor(20),
        vec![k1_v2.clone(), k2_v2.clone()],
        later_ts + 1_000,
    );
    let mut all = vec![k1_v1.clone(), k1_v2.clone(), k2_v2.clone()];
    attribute(&mut all, std::slice::from_ref(h));
    one_shot.ingest(
        "/src-v2",
        Some(cursor(20)),
        cursor(20),
        all[1..].to_vec(),
        later_ts + 2_000,
    );
    let ver = one_shot.remember_phrase(base_ts + 10_000);
    assert_eq!(
        one_shot
            .verify(&VerifyScope::Version(ver), later_ts + 3_000)
            .promoted,
        0
    );
    assert_eq!(
        one_shot.bootstrap_bases(later_ts + 4_000),
        Vec::<EffectiveBasis>::new()
    );
    one_shot.transcript_snapshot(later_ts + 5_000)
}

fn assert_case_a_repromotes(
    gradual: &mut StoreEnv,
    raw_all: &[NormalizedEvent],
    records: &[T3Message],
    later_ts: i64,
) {
    let mut step3 = raw_all.to_vec();
    attribute(&mut step3, records);
    assert_eq!(step3[1].author_basis, "t3_user_web");
    assert_eq!(step3[2].author_basis, "t3_user_web");
    let rep = gradual.ingest(
        "/src-v2",
        Some(cursor(20)),
        cursor(20),
        step3[1..].to_vec(),
        later_ts + 6_000,
    );
    assert_eq!(
        gradual
            .verify(
                &VerifyScope::Events(rep.affected_event_ids),
                later_ts + 7_000
            )
            .promoted,
        1
    );
    assert_eq!(
        gradual.bootstrap_bases(later_ts + 8_000),
        vec![EffectiveBasis::HumanVerbatim]
    );
    let final_events = gradual.transcript_snapshot(later_ts + 9_000);
    assert_eq!(
        final_events[0].0,
        expected_event_id(
            &raw_all[1],
            AuthorKind::Human,
            OriginKind::Direct,
            "t3_user_web",
            &[]
        )
    );
    assert_eq!(final_events[0].1, AuthorKind::Human);
    assert_eq!(final_events[1].1, AuthorKind::Human);
}

/// Case A: parser v1 matches `k1` via `client_id`, then parser v2 drops `client_id` while `k2`
/// appears at the record's timestamp. Re-attribution must revoke `k1` to `t3_unmatched` (so only
/// `k2` stays `human`), revoke the `human_verbatim` memory backed by `k1`, match the one-shot
/// store exactly, and allow re-promotion once a record for `k1` arrives.
#[test]
fn parser_upgrade_dropping_client_id_revokes_prior_human_verdict_and_memory() {
    let base_ts = 1_797_987_600_000_i64;
    let later_ts = base_ts + 180_000;

    let k1_v1 = make_codex_prompt("k1", 1, 1, base_ts, Some("h"));
    let k1_v2 = make_codex_prompt("k1", 1, 2, base_ts, None);
    let k2_v2 = make_codex_prompt("k2", 2, 2, later_ts, None);
    let h = t3_msg("h", "user", "web", PHRASE, later_ts);
    let h_for_k1 = t3_msg("h-k1", "user", "web", PHRASE, base_ts);

    let mut gradual = StoreEnv::new("codex", "sess-case-a", base_ts);
    gradual.ingest(
        "/src-v1",
        None,
        cursor(10),
        vec![k1_v1.clone()],
        base_ts + 1_000,
    );
    let mut step1_ev = vec![k1_v1.clone()];
    attribute(&mut step1_ev, std::slice::from_ref(&h));
    assert_eq!(step1_ev[0].author_basis, "t3_user_web");
    gradual.ingest(
        "/src-v1",
        Some(cursor(10)),
        cursor(10),
        step1_ev,
        base_ts + 2_000,
    );

    // Memory recorded 10s after `k1`: window `[base_ts + 10s - 24h, base_ts + 130s]` includes `k1`
    // and excludes `k2` (`base_ts + 180s`).
    let m1_ver = gradual.remember_phrase(base_ts + 10_000);
    assert_eq!(
        gradual
            .verify(&VerifyScope::Version(m1_ver), base_ts + 11_000)
            .promoted,
        1
    );
    assert_eq!(
        gradual.bootstrap_bases(base_ts + 12_000),
        vec![EffectiveBasis::HumanVerbatim]
    );

    gradual.ingest(
        "/src-v2",
        None,
        cursor(20),
        vec![k1_v2.clone(), k2_v2.clone()],
        later_ts + 1_000,
    );
    let raw_all = [k1_v1.clone(), k1_v2.clone(), k2_v2.clone()];
    let mut step2 = raw_all.to_vec();
    attribute(&mut step2, std::slice::from_ref(&h));
    assert_eq!(step2[0], k1_v1);
    assert_eq!(step2[1].author_basis, "t3_unmatched");
    assert_eq!(step2[2].author_basis, "t3_user_web");

    let step2_rep = gradual.ingest(
        "/src-v2",
        Some(cursor(20)),
        cursor(20),
        step2[1..].to_vec(),
        later_ts + 2_000,
    );
    assert_eq!(
        gradual
            .verify(
                &VerifyScope::Events(step2_rep.affected_event_ids),
                later_ts + 3_000,
            )
            .revoked,
        1
    );
    assert_eq!(
        gradual.bootstrap_bases(later_ts + 4_000),
        Vec::<EffectiveBasis>::new()
    );

    let gradual_events = gradual.transcript_snapshot(later_ts + 5_000);
    let one_shot_events = run_case_a_one_shot(&k1_v1, &k1_v2, &k2_v2, &h, base_ts, later_ts);
    assert_eq!(gradual_events, one_shot_events);
    assert_eq!(
        gradual_events,
        vec![
            expected_row(
                &k1_v2,
                AuthorKind::Unknown,
                OriginKind::Unknown,
                "t3_unmatched",
                &[],
            ),
            expected_row(
                &k2_v2,
                AuthorKind::Human,
                OriginKind::Direct,
                "t3_user_web",
                &[],
            ),
        ]
    );

    assert_case_a_repromotes(&mut gradual, &raw_all, &[h, h_for_k1], later_ts);
}

fn parse_claude_transcript(
    dir: &Path,
    session_uuid: &str,
    text: &str,
) -> (String, Vec<NormalizedEvent>) {
    let claude_home = dir.join("claude_home");
    let proj_dir = claude_home.join("projects").join("work-siltbed-test");
    fs::create_dir_all(&proj_dir).unwrap();
    let path = proj_dir.join(format!("{session_uuid}.jsonl"));
    let line = json!({
        "type": "user",
        "uuid": "u-claude-1",
        "sessionId": session_uuid,
        "timestamp": "2026-12-23T01:00:00.000Z",
        "cwd": "/work/siltbed-test",
        "promptSource": "sdk",
        "message": { "role": "user", "content": text }
    });
    fs::write(&path, format!("{line}\n")).unwrap();

    let disc = ClaudeAdapter.discover(&VendorHomes {
        claude: Some(claude_home),
        ..VendorHomes::default()
    });
    assert_eq!(disc.sources.len(), 1);
    let source = &disc.sources[0];
    let mut reader = ClaudeAdapter.open(source, &SourceState::default()).unwrap();
    let mut events = Vec::new();
    loop {
        let batch = reader.next_batch(&ParseLimits::default()).unwrap();
        events.extend(batch.events);
        if batch.at_end {
            break;
        }
    }
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].author_kind, AuthorKind::Unknown);
    assert_eq!(events[0].author_basis, "sdk_unattributed");
    (source.locator.clone(), events)
}

fn run_case_b_one_shot(
    session_uuid: &str,
    locator: &str,
    raw_events: &[NormalizedEvent],
    remaining_after_move: &[T3Message],
    base_ts: i64,
) -> Vec<EventSnapshotRow> {
    let mut one_shot = StoreEnv::new("claude_code", session_uuid, base_ts);
    one_shot.ingest(
        locator,
        None,
        cursor(100),
        raw_events.to_vec(),
        base_ts + 1_000,
    );
    let mut attributed = raw_events.to_vec();
    attribute(&mut attributed, remaining_after_move);
    one_shot.ingest(
        locator,
        Some(cursor(100)),
        cursor(100),
        attributed,
        base_ts + 10_000,
    );
    let ver = one_shot.remember_phrase(base_ts + 5_000);
    assert_eq!(
        one_shot
            .verify(&VerifyScope::Version(ver), base_ts + 11_000)
            .promoted,
        0
    );
    assert_eq!(
        one_shot.bootstrap_bases(base_ts + 12_000),
        Vec::<EffectiveBasis>::new()
    );
    one_shot.transcript_snapshot(base_ts + 13_000)
}

fn assert_case_b_restores(
    gradual: &mut StoreEnv,
    locator: &str,
    raw_events: &[NormalizedEvent],
    initial_msgs: &[T3Message],
    expected_t3_spans: &[QuotedSpan],
    base_ts: i64,
) {
    let mut step3 = raw_events.to_vec();
    attribute(&mut step3, initial_msgs);
    assert_eq!(step3[0].author_basis, "t3_user_web");
    assert_eq!(step3[0].t3_quoted_spans, expected_t3_spans);
    let rep = gradual.ingest(
        locator,
        Some(cursor(100)),
        cursor(100),
        step3,
        base_ts + 20_000,
    );
    assert_eq!(
        gradual
            .verify(
                &VerifyScope::Events(rep.affected_event_ids),
                base_ts + 21_000
            )
            .promoted,
        1
    );
    assert_eq!(
        gradual.bootstrap_bases(base_ts + 22_000),
        vec![EffectiveBasis::HumanVerbatim]
    );
    assert_eq!(
        gradual.transcript_snapshot(base_ts + 23_000),
        vec![(
            expected_event_id(
                &raw_events[0],
                AuthorKind::Human,
                OriginKind::Direct,
                "t3_user_web",
                expected_t3_spans,
            ),
            AuthorKind::Human,
            Some(base_ts),
            raw_events[0].text.clone(),
        )]
    );
}

fn run_moved_thread_scenario(
    prompt_text: &str,
    expected_initial_t3_spans: &[QuotedSpan],
    remaining_after_move: &[T3Message],
) {
    let session_uuid = "00000000-0000-4000-8000-000000000042";
    let base_ts = 1_797_987_600_000_i64; // 2026-12-23T01:00:00.000Z

    let log_dir = TempDir::new().unwrap();
    let (locator, raw_events) = parse_claude_transcript(log_dir.path(), session_uuid, prompt_text);

    let mut initial_msgs = vec![t3_msg("m-human", "user", "web", PHRASE, base_ts)];
    initial_msgs.extend(remaining_after_move.iter().cloned());

    let mut gradual = StoreEnv::new("claude_code", session_uuid, base_ts);
    gradual.ingest(
        &locator,
        None,
        cursor(100),
        raw_events.clone(),
        base_ts + 1_000,
    );
    let mut step1 = raw_events.clone();
    attribute(&mut step1, &initial_msgs);
    assert_eq!(step1[0].author_basis, "t3_user_web");
    assert_eq!(step1[0].t3_quoted_spans, expected_initial_t3_spans);
    gradual.ingest(
        &locator,
        Some(cursor(100)),
        cursor(100),
        step1,
        base_ts + 2_000,
    );

    let mem_ver = gradual.remember_phrase(base_ts + 5_000);
    assert_eq!(
        gradual
            .verify(&VerifyScope::Version(mem_ver), base_ts + 6_000)
            .promoted,
        1
    );
    assert_eq!(
        gradual.bootstrap_bases(base_ts + 7_000),
        vec![EffectiveBasis::HumanVerbatim]
    );

    let mut step2 = raw_events.clone();
    attribute(&mut step2, remaining_after_move);
    assert_eq!(step2[0].author_kind, AuthorKind::Unknown);
    assert_eq!(step2[0].author_basis, "t3_unmatched");
    assert_eq!(step2[0].t3_quoted_spans, Vec::<QuotedSpan>::new());
    let step2_rep = gradual.ingest(
        &locator,
        Some(cursor(100)),
        cursor(100),
        step2,
        base_ts + 10_000,
    );
    assert_eq!(
        gradual
            .verify(
                &VerifyScope::Events(step2_rep.affected_event_ids),
                base_ts + 11_000,
            )
            .revoked,
        1
    );
    assert_eq!(
        gradual.bootstrap_bases(base_ts + 12_000),
        Vec::<EffectiveBasis>::new()
    );

    let gradual_events = gradual.transcript_snapshot(base_ts + 13_000);
    let one_shot_events = run_case_b_one_shot(
        session_uuid,
        &locator,
        &raw_events,
        remaining_after_move,
        base_ts,
    );
    assert_eq!(gradual_events, one_shot_events);
    assert_eq!(
        gradual_events,
        vec![(
            expected_event_id(
                &raw_events[0],
                AuthorKind::Unknown,
                OriginKind::Unknown,
                "t3_unmatched",
                &[],
            ),
            AuthorKind::Unknown,
            Some(base_ts),
            prompt_text.to_string(),
        )]
    );

    assert_case_b_restores(
        &mut gradual,
        &locator,
        &raw_events,
        &initial_msgs,
        expected_initial_t3_spans,
        base_ts,
    );
}

/// Case B: Claude transcript initially attributed via thread `t1` (human) alongside unrelated
/// thread `t2` (agent). Moving `t1` away leaves only `t2`'s agent record; re-attribution must
/// revoke to `t3_unmatched` (clearing any `t3_quoted_spans`) and stop injecting the memory, then
/// restore both once `t1` returns.
#[test]
fn moving_thread_away_with_unrelated_agent_thread_revokes_and_restores() {
    let base_ts = 1_797_987_600_000_i64;
    let unrelated_agent = t3_msg(
        "m-agent-t2",
        "agent",
        "server",
        "Unrelated delegated task from another thread.",
        base_ts,
    );
    run_moved_thread_scenario(PHRASE, &[], std::slice::from_ref(&unrelated_agent));
    let wrapped = format!("Wrapper note.\n\n{PHRASE}");
    run_moved_thread_scenario(&wrapped, &[QuotedSpan::new(0, 15)], &[unrelated_agent]);
}

/// Case B variant: moving the only mapped thread away leaves zero T3 records (`&[]`).
#[test]
fn moving_only_thread_away_leaving_zero_t3_records_revokes_and_restores() {
    run_moved_thread_scenario(PHRASE, &[], &[]);
}
