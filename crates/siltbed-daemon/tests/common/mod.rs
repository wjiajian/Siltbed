#![allow(dead_code)]

use std::collections::HashSet;
use std::fs;
use std::path::Path;

use serde_json::json;
use siltbed_adapters::{ClaudeAdapter, ParseLimits, SourceState, TranscriptAdapter, VendorHomes};
use siltbed_core::ids::{EventId, ProjectId};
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
    SessionInput, TruthStore, recall,
};
use tempfile::TempDir;

pub const PHRASE: &str = "Always run unit tests before committing.";

pub type EventSnapshotRow = (String, AuthorKind, Option<i64>, String);

pub struct StoreEnv {
    _dir: TempDir,
    pub provider: String,
    pub session_id: String,
    pub truth: TruthStore,
    pub index: IndexStore,
    pub project_id: ProjectId,
}

impl StoreEnv {
    pub fn new(provider: &str, session_id: &str, now_ms: i64) -> Self {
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

    pub fn ingest(
        &mut self,
        locator: &str,
        expected_cursor: Option<SourceCursor>,
        next_cursor: SourceCursor,
        events: Vec<NormalizedEvent>,
        now_ms: i64,
    ) -> IngestReport {
        let parser_version = events.first().map_or(1, |ev| ev.parser_version);
        let author_rule_version = events.first().map_or(1, |ev| ev.author_rule_version);
        let batch = IngestBatch {
            provider: self.provider.clone(),
            locator: locator.into(),
            expected_cursor,
            next_cursor,
            fingerprint: None,
            parser_version,
            author_rule_version,
            file: None,
            reread: false,
            sessions: vec![SessionInput {
                native_session_id: self.session_id.clone(),
                project_id: Some(self.project_id.clone()),
                parent_native_session_id: None,
                parent_from_t3: false,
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

    pub fn remember_quote(&mut self, topic_key: &str, quote: &str, recorded_at: i64) {
        let req = RememberRequest {
            actor: WriteActor::Agent,
            scope: Scope::Project,
            project_id: Some(self.project_id.clone()),
            origin_project_id: Some(self.project_id.clone()),
            lifecycle: Lifecycle::Durable,
            topic_key: Some(topic_key.into()),
            memory_id: None,
            expected_version: None,
            supersedes_memory_id: None,
            supersede_decision: None,
            category: Category::Workflow,
            stance: Stance::Affirmed,
            title: format!("Rule {topic_key}"),
            body: quote.into(),
            reason: "User stated workflow rule".into(),
            quote: Some(quote.into()),
            unverified_quote: None,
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
        let outcome = self.truth.remember(&req, recorded_at).unwrap();
        assert!(
            matches!(outcome, RememberOutcome::Written { .. }),
            "unexpected remember outcome: {outcome:?}"
        );
    }

    pub fn remember_phrase(&mut self, recorded_at: i64) {
        self.remember_quote("testing-policy", PHRASE, recorded_at);
    }

    pub fn finish_all_attribution(
        &mut self,
        judged: &HashSet<String>,
        now_ms: i64,
    ) -> (usize, Vec<EventId>, usize) {
        let mut after: Option<String> = None;
        let mut total_updated = 0usize;
        let mut affected = Vec::new();
        let mut pages = 0usize;
        loop {
            let rep = self
                .truth
                .finish_attribution(
                    &self.provider,
                    &self.session_id,
                    judged,
                    &[0u8; 32],
                    after.as_deref(),
                    now_ms,
                )
                .unwrap();
            pages += 1;
            assert!(
                rep.events_updated <= 200,
                "page {pages} updated {} (> 200)",
                rep.events_updated
            );
            total_updated += rep.events_updated;
            affected.extend(rep.affected_event_ids);
            if rep.next.is_none() {
                break;
            }
            after = rep.next;
        }
        (total_updated, affected, pages)
    }

    pub fn verify(&mut self, now_ms: i64) -> (usize, usize) {
        verify_all_changes(&mut self.truth, now_ms)
    }

    pub fn bootstrap_bases(&self, now_ms: i64) -> Vec<EffectiveBasis> {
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

    pub fn bootstrap_rendered(&self, now_ms: i64) -> String {
        let query = BootstrapQuery {
            project_id: Some(self.project_id.clone()),
        };
        let entries = self
            .truth
            .query_bootstrap_candidates(&query, now_ms)
            .unwrap();
        siltbed_core::bootstrap::render_bootstrap(&entries, 4_000, now_ms)
    }

    /// Enumerate all transcript events through the public `recall` API across all pages,
    /// returning `(event_id, author_kind, occurred_at, snippet_text)` ordered by
    /// `(occurred_at, event_id)`.
    pub fn transcript_snapshot(&mut self, now_ms: i64) -> Vec<EventSnapshotRow> {
        self.index.catch_up(&self.truth).unwrap();
        let mut out = Vec::new();
        let mut cursor = None;
        loop {
            let req = RecallRequest {
                queries: Vec::new(),
                layer: RecallLayer::Transcripts,
                projects: RecallProjectFilter::Only(self.project_id.clone()),
                limit: 50,
                cursor,
                ..RecallRequest::default()
            };
            let RecallOutcome::Ok(result) = recall(&self.truth, &self.index, &req, now_ms).unwrap()
            else {
                panic!("expected valid recall");
            };
            for hit in result.hits {
                match hit.item {
                    RecallHitItem::Event(ev) => out.push((
                        ev.event_id.as_str().to_string(),
                        ev.author_kind,
                        ev.occurred_at,
                        ev.snippet.text,
                    )),
                    RecallHitItem::Memory(_) => {
                        panic!("unexpected memory hit in transcript layer")
                    }
                }
            }
            if result.next_cursor.is_none() {
                break;
            }
            cursor = result.next_cursor;
        }
        out.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.0.cmp(&b.0)));
        out
    }
}

/// Verify evidence against every event change so far, as the daemon does after each round (§3.9).
/// Returns how many rows were promoted and how many were revoked.
pub fn verify_all_changes(truth: &mut TruthStore, now_ms: i64) -> (usize, usize) {
    let (mut promoted, mut revoked) = (0, 0);
    loop {
        let progress = truth.verify_changed_events(now_ms).unwrap();
        promoted += progress.report.promoted;
        revoked += progress.report.revoked;
        if !progress.more {
            return (promoted, revoked);
        }
    }
}

pub fn cursor(byte_offset: u64) -> SourceCursor {
    SourceCursor {
        byte_offset,
        item: 0,
    }
}

pub fn expected_event_id(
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

pub fn expected_row(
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

pub fn make_codex_prompt(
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

pub fn t3_msg(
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

pub fn parse_claude_transcript(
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
