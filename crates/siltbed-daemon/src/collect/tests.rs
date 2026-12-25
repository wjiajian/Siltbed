use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::json;
use siltbed_adapters::{
    AdapterVersions, ParseBatch, ParseLimits, SessionMeta, SourceState as AdapterSourceState,
    VendorHomes,
};
use siltbed_core::ingest::{SourceCursor, derive_session_id};
use siltbed_core::model::{Category, EffectiveBasis, Lifecycle, Scope, Stance};
use siltbed_core::paths::SiltbedPaths;
use siltbed_core::t3::{T3Message, T3Session};
use siltbed_core::trust::WriteActor;
use siltbed_store::{
    BootstrapQuery, PurgePlanOutcome, PurgeTarget, RememberOutcome, RememberRequest, SourceFile,
    SourceState as StoredSourceState, StoreError, TruthStore,
};
use tempfile::TempDir;

use super::logic::{
    AttributionCheckInput, AttributionCheckState, DAY_MS, DEBOUNCE_DELAY, FileSig, HOUR_MS,
    MAX_BACKOFF_MS, MAX_DEBOUNCE_WAIT, MIN_ROUND_GAP, MINUTE_MS, RECONCILE_INTERVAL, ReadPlan,
    SourceOrderKey, T3FileSig, backoff_duration_ms, compute_attribution_stamp,
    next_auto_round_deadline, plan_source_read, project_identity_from_meta,
    should_check_attribution, should_submit_batch, sort_sources_by_mtime_desc,
};
use super::round::contain;
use super::{CollectError, CollectorConfig, Shared, StopGuard, spawn_with_limits};
use crate::writer::{self, Priority};

fn sig(len: u64, mtime_ns: i64) -> FileSig {
    FileSig {
        len,
        mtime_ns,
        #[cfg(unix)]
        dev: 1,
        #[cfg(unix)]
        ino: 1,
    }
}

#[test]
fn pure_source_ordering_prefers_newest_mtime_and_breaks_ties_deterministically() {
    let mut items = vec![
        ("codex", "b", Some(100)),
        ("claude_code", "z", Some(300)),
        ("antigravity", "a", None),
        ("claude_code", "a", Some(300)),
        ("codex", "a", Some(100)),
        ("claude_code", "b", None),
    ];
    sort_sources_by_mtime_desc(&mut items, |&(provider, locator, mtime_ns)| {
        SourceOrderKey {
            provider,
            locator,
            mtime_ns,
        }
    });
    assert_eq!(
        items,
        vec![
            ("claude_code", "a", Some(300)),
            ("claude_code", "z", Some(300)),
            ("codex", "a", Some(100)),
            ("codex", "b", Some(100)),
            ("antigravity", "a", None),
            ("claude_code", "b", None),
        ]
    );
}

#[test]
fn pure_backoff_doubles_from_one_minute_up_to_one_hour() {
    assert_eq!(backoff_duration_ms(1), MINUTE_MS);
    assert_eq!(backoff_duration_ms(2), 2 * MINUTE_MS);
    assert_eq!(backoff_duration_ms(3), 4 * MINUTE_MS);
    assert_eq!(backoff_duration_ms(4), 8 * MINUTE_MS);
    assert_eq!(backoff_duration_ms(5), 16 * MINUTE_MS);
    assert_eq!(backoff_duration_ms(6), 32 * MINUTE_MS);
    assert_eq!(backoff_duration_ms(7), MAX_BACKOFF_MS);
    assert_eq!(backoff_duration_ms(20), MAX_BACKOFF_MS);
}

#[test]
fn pure_plan_source_read_handles_versions_and_t3_deferral() {
    let file = SourceFile {
        len: 100,
        mtime_ns: 5_000,
    };
    let stored = StoredSourceState {
        source_id: 1,
        cursor: SourceCursor {
            byte_offset: 100,
            item: 0,
        },
        fingerprint: Some("0123456789abcdef".into()),
        parser_version: 1,
        author_rule_version: 1,
        file: Some(file),
    };
    let v11 = AdapterVersions {
        parser: 1,
        author_rule: 1,
    };
    let v21 = AdapterVersions {
        parser: 2,
        author_rule: 1,
    };
    let v12 = AdapterVersions {
        parser: 1,
        author_rule: 2,
    };

    assert_eq!(
        plan_source_read(None, file, v11, false, false),
        ReadPlan::Incremental
    );
    assert_eq!(
        plan_source_read(Some(&stored), file, v11, false, false),
        ReadPlan::Skip
    );
    let changed_file = SourceFile {
        len: 120,
        mtime_ns: 5_000,
    };
    assert_eq!(
        plan_source_read(Some(&stored), changed_file, v11, false, false),
        ReadPlan::Incremental
    );

    // Parser upgrade is never deferred even when T3 is unavailable.
    assert_eq!(
        plan_source_read(Some(&stored), file, v21, true, false),
        ReadPlan::RereadFromStart
    );
    // Author-rule upgrade IS deferred for T3-hosted sessions while T3 is unavailable.
    assert_eq!(
        plan_source_read(Some(&stored), file, v12, true, false),
        ReadPlan::Skip
    );
    // Once T3 is available (or for non-T3 sessions), author-rule upgrade rereads from start.
    assert_eq!(
        plan_source_read(Some(&stored), file, v12, true, true),
        ReadPlan::RereadFromStart
    );
    assert_eq!(
        plan_source_read(Some(&stored), file, v12, false, false),
        ReadPlan::RereadFromStart
    );
}

#[test]
fn pure_should_submit_batch_saves_empty_eof_metadata_and_rereads() {
    let file = SourceFile {
        len: 200,
        mtime_ns: 10,
    };
    let stored = StoredSourceState {
        source_id: 1,
        cursor: SourceCursor {
            byte_offset: 200,
            item: 0,
        },
        fingerprint: Some("0123456789abcdef".into()),
        parser_version: 1,
        author_rule_version: 1,
        file: Some(file),
    };
    let ver = AdapterVersions {
        parser: 1,
        author_rule: 1,
    };
    let unchanged_eof = ParseBatch {
        session: None,
        events: Vec::new(),
        issues: Vec::new(),
        parser_version: 1,
        next: AdapterSourceState {
            cursor: stored.cursor.clone(),
            fingerprint: stored.fingerprint.clone(),
        },
        restarted: false,
        at_end: true,
    };
    assert!(!should_submit_batch(
        &unchanged_eof,
        Some(&stored),
        Some(&stored.cursor),
        file,
        ver,
        true,
        false,
    ));

    // File mtime/len changed at EOF -> must submit empty batch to persist new file metadata.
    let newer_file = SourceFile {
        len: 200,
        mtime_ns: 20,
    };
    assert!(should_submit_batch(
        &unchanged_eof,
        Some(&stored),
        Some(&stored.cursor),
        newer_file,
        ver,
        true,
        false,
    ));

    // Emptied file (`reread = true`, `session = None`, `events = []`) -> must submit.
    let emptied = ParseBatch {
        next: AdapterSourceState::default(),
        restarted: true,
        ..unchanged_eof.clone()
    };
    assert!(should_submit_batch(
        &emptied,
        Some(&stored),
        Some(&stored.cursor),
        SourceFile {
            len: 0,
            mtime_ns: 30,
        },
        ver,
        true,
        true,
    ));
}

#[test]
fn pure_should_check_attribution_and_stamp_cover_all_triggers() {
    let sig1 = T3FileSig {
        main: Some(sig(100, 1)),
        wal: None,
    };
    let sig2 = T3FileSig {
        main: Some(sig(100, 1)),
        wal: Some(sig(4096, 2)),
    };
    let locs = vec!["loc-a".to_string()];
    let own = vec!["t1".to_string()];
    let unplaced: Vec<String> = Vec::new();
    let base_now = 10 * DAY_MS;

    let last = AttributionCheckState {
        locators: locs.clone(),
        own_thread_ids: own.clone(),
        unplaced_thread_ids: std::sync::Arc::from(unplaced.as_slice()),
        t3_sig: sig1,
        checked_at_ms: base_now - 10 * MINUTE_MS,
    };

    // Unchanged T3, not due, has stamp, already checked -> skip.
    assert!(!should_check_attribution(&AttributionCheckInput {
        due: false,
        has_stored_stamp: true,
        last_check: Some(&last),
        current_locators: &locs,
        current_own_thread_ids: &own,
        current_unplaced_thread_ids: &unplaced,
        current_t3_sig: sig1,
        last_event_at: Some(base_now - MINUTE_MS),
        now_ms: base_now,
    }));

    // Unplaced thread changed -> must recheck even if T3 sig matched and session is old.
    let unplaced_changed = vec!["u1".to_string()];
    assert!(should_check_attribution(&AttributionCheckInput {
        due: false,
        has_stored_stamp: true,
        last_check: Some(&last),
        current_locators: &locs,
        current_own_thread_ids: &own,
        current_unplaced_thread_ids: &unplaced_changed,
        current_t3_sig: sig1,
        last_event_at: Some(base_now - 5 * DAY_MS),
        now_ms: base_now,
    }));

    // T3 WAL changed + recent session (< 24h) -> check immediately.
    assert!(should_check_attribution(&AttributionCheckInput {
        due: false,
        has_stored_stamp: true,
        last_check: Some(&last),
        current_locators: &locs,
        current_own_thread_ids: &own,
        current_unplaced_thread_ids: &unplaced,
        current_t3_sig: sig2,
        last_event_at: Some(base_now - DAY_MS),
        now_ms: base_now,
    }));

    // T3 WAL changed + old session (> 24h) + checked 10m ago -> wait until 1h elapsed.
    assert!(!should_check_attribution(&AttributionCheckInput {
        due: false,
        has_stored_stamp: true,
        last_check: Some(&last),
        current_locators: &locs,
        current_own_thread_ids: &own,
        current_unplaced_thread_ids: &unplaced,
        current_t3_sig: sig2,
        last_event_at: Some(base_now - DAY_MS - 1),
        now_ms: base_now,
    }));
    assert!(should_check_attribution(&AttributionCheckInput {
        due: false,
        has_stored_stamp: true,
        last_check: Some(&last),
        current_locators: &locs,
        current_own_thread_ids: &own,
        current_unplaced_thread_ids: &unplaced,
        current_t3_sig: sig2,
        last_event_at: Some(base_now - DAY_MS - 1),
        now_ms: last.checked_at_ms + HOUR_MS,
    }));

    // Stamp changes when any field of a T3Message changes (even with same message count).
    let m1 = T3Message {
        message_id: "m1".into(),
        created_by: "user".into(),
        creation_source: "web".into(),
        is_notification: false,
        text: Some("hello".into()),
        created_at: Some(1_000),
    };
    let mut m2 = m1.clone();
    m2.created_by = "agent".into();
    assert_ne!(
        compute_attribution_stamp(&locs, &own, &unplaced, &[m1]),
        compute_attribution_stamp(&locs, &own, &unplaced, &[m2]),
    );
}

#[test]
fn pure_project_identity_filters_root_and_home_via_project_cwd() {
    let home = Path::new("/Users/tester");
    let home_meta = SessionMeta {
        native_session_id: "s1".into(),
        cwd: Some("/Users/tester".into()),
        ..SessionMeta::default()
    };
    assert_eq!(
        project_identity_from_meta(Some(&home_meta), None, Some(home)),
        None
    );

    let root_meta = SessionMeta {
        native_session_id: "s2".into(),
        cwd: Some("/".into()),
        ..SessionMeta::default()
    };
    let t3_home = T3Session {
        provider: "claude_code".into(),
        native_session_id: "s2".into(),
        thread_ids: vec!["t1".into()],
        title: None,
        workspace_root: Some(Arc::from("/Users/tester/")),
        parent_native_session_id: None,
    };
    assert_eq!(
        project_identity_from_meta(Some(&root_meta), Some(&t3_home), Some(home)),
        None
    );

    let app_meta = SessionMeta {
        native_session_id: "s3".into(),
        cwd: Some("/Users/tester/app".into()),
        ..SessionMeta::default()
    };
    let id = project_identity_from_meta(Some(&app_meta), None, Some(home)).unwrap();
    assert_eq!(id.cwd.as_deref(), Some("/Users/tester/app"));
}

#[test]
fn pure_auto_round_deadline_enforces_debounce_min_gap_and_reconcile() {
    let t0 = Instant::now();
    // First startup round runs immediately.
    assert_eq!(next_auto_round_deadline(None, None, None), None);
    // Quiet -> 60 s reconcile.
    assert_eq!(
        next_auto_round_deadline(Some(t0), None, None),
        Some(t0 + RECONCILE_INTERVAL)
    );
    // Dirty 100 ms after round end -> held until 2 s min gap.
    let dirty = t0 + Duration::from_millis(100);
    assert_eq!(
        next_auto_round_deadline(Some(t0), Some(dirty), Some(dirty)),
        Some(t0 + MIN_ROUND_GAP)
    );
    // Dirty 5 s after round end -> fires after 500 ms debounce.
    let later = t0 + Duration::from_secs(5);
    assert_eq!(
        next_auto_round_deadline(Some(t0), Some(later), Some(later)),
        Some(later + DEBOUNCE_DELAY)
    );
    // Continuous edits capped at MAX_DEBOUNCE_WAIT from first dirty event.
    let continuous = later + Duration::from_secs(3);
    assert_eq!(
        next_auto_round_deadline(Some(t0), Some(later), Some(continuous)),
        Some(later + MAX_DEBOUNCE_WAIT)
    );
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn different_batch_sizes_produce_identical_evidence_promotion_and_purge_preview() {
    use std::fmt::Write as _;

    const SESSION_UUID: &str = "11111111-1111-4111-8111-111111111111";
    const QUOTE: &str = "Always run unit tests before committing.";

    let mut transcript = String::new();
    for line in [
        json!({
            "type": "user",
            "uuid": "u-1",
            "sessionId": SESSION_UUID,
            "timestamp": "2026-12-22T10:00:00.000Z",
            "cwd": "/work/batch-demo",
            "origin": {"kind": "human"},
            "message": {"role": "user", "content": QUOTE}
        }),
        json!({
            "type": "assistant",
            "uuid": "a-1",
            "sessionId": SESSION_UUID,
            "timestamp": "2026-12-22T10:00:05.000Z",
            "message": {"role": "assistant", "content": [{"type": "text", "text": "Understood."}]}
        }),
        json!({
            "type": "user",
            "uuid": "u-2",
            "sessionId": SESSION_UUID,
            "timestamp": "2026-12-22T10:01:00.000Z",
            "cwd": "/work/batch-demo",
            "origin": {"kind": "human"},
            "message": {"role": "user", "content": "Never force push to main."}
        }),
        json!({
            "type": "assistant",
            "uuid": "a-2",
            "sessionId": SESSION_UUID,
            "timestamp": "2026-12-22T10:01:05.000Z",
            "message": {"role": "assistant", "content": [{"type": "text", "text": "Noted."}]}
        }),
        json!({
            "type": "user",
            "uuid": "u-3",
            "sessionId": SESSION_UUID,
            "timestamp": "2026-12-22T10:02:00.000Z",
            "cwd": "/work/batch-demo",
            "origin": {"kind": "human"},
            "message": {"role": "user", "content": "Follow up message three."}
        }),
    ] {
        let _ = writeln!(&mut transcript, "{line}");
    }

    let run_with_limits = |limits: ParseLimits| {
        let transcript = transcript.clone();
        async move {
            let tmp = TempDir::new().unwrap();
            let store_dir = tmp.path().join("siltbed");
            let claude_home = tmp.path().join("claude");
            let proj_dir = claude_home.join("projects/-work-batch-demo");
            fs::create_dir_all(&proj_dir).unwrap();
            fs::write(proj_dir.join(format!("{SESSION_UUID}.jsonl")), &transcript).unwrap();

            let paths = SiltbedPaths::from_root(&store_dir);
            let truth = TruthStore::open_or_init(&paths).unwrap();
            let (writer_handle, writer_thread) = writer::spawn(truth).unwrap();

            let now_ms = 1_797_933_800_000_i64; // 2026-12-22T10:03:20Z
            let clock = Arc::new(move || now_ms);
            let cfg = CollectorConfig {
                paths: paths.clone(),
                home: Some(PathBuf::from("/Users/nobody")),
                homes: VendorHomes {
                    claude: Some(claude_home),
                    ..VendorHomes::default()
                },
                clock,
            };
            let (collector, collector_thread) =
                spawn_with_limits(cfg, writer_handle.clone(), limits).unwrap();

            let report = collector.scan().await.unwrap();
            assert_eq!(report.sources_scanned, 1);

            // Remember a rule quoting the first user message, then run another scan to verify.
            let ro = TruthStore::open_read_only(&paths.store_db()).unwrap();
            let projects = ro.list_projects().unwrap();
            assert_eq!(projects.len(), 1);
            let project_id = projects[0].project_id.clone();

            let req = RememberRequest {
                actor: WriteActor::Agent,
                scope: Scope::Project,
                project_id: Some(project_id.clone()),
                origin_project_id: Some(project_id.clone()),
                lifecycle: Lifecycle::Durable,
                topic_key: Some("run-tests".into()),
                memory_id: None,
                expected_version: None,
                supersedes_memory_id: None,
                supersede_decision: None,
                category: Category::Workflow,
                stance: Stance::Affirmed,
                title: "Testing rule".into(),
                body: QUOTE.into(),
                reason: "User rule".into(),
                quote: Some(QUOTE.into()),
                unverified_quote: None,
                refs: Vec::new(),
                provider: Some("claude_code".into()),
                native_session_id: Some(SESSION_UUID.into()),
                git_branch: None,
                confidence: 0.9,
                valid_from: None,
                valid_to: None,
                expires_at: None,
                idempotency_key: None,
                allow_global_policy_override: false,
            };
            let mem_id = match writer_handle
                .run(Priority::High, move |t| t.remember(&req, now_ms))
                .await
                .unwrap()
            {
                RememberOutcome::Written { state, .. } => state.memory_id,
                other => panic!("unexpected remember outcome: {other:?}"),
            };

            let _ = collector.scan().await.unwrap();

            let detail = ro
                .open_memory(&mem_id, None, false, now_ms)
                .unwrap()
                .unwrap();
            let boot: Vec<(Option<EffectiveBasis>, Option<String>)> = ro
                .query_bootstrap_candidates(
                    &BootstrapQuery {
                        project_id: Some(project_id),
                    },
                    now_ms,
                )
                .unwrap()
                .into_iter()
                .map(|e| (e.effective_basis, e.verified_quote))
                .collect();
            let PurgePlanOutcome::Planned(plan) = ro
                .plan_purge(&PurgeTarget::Session(derive_session_id(
                    "claude_code",
                    SESSION_UUID,
                )))
                .unwrap()
            else {
                panic!("expected purge plan");
            };

            collector_thread.shut_down();
            writer_thread.shut_down();

            (
                detail.effective_basis,
                detail
                    .version
                    .evidence
                    .into_iter()
                    .map(|e| (e.ord, e.event_id, e.source_state))
                    .collect::<Vec<_>>(),
                boot,
                plan.sessions_to_delete,
                plan.events_to_delete,
                plan.memories_to_delete,
                plan.retained_memories.len(),
                plan.sessions_to_scrub_text,
            )
        }
    };

    let small = run_with_limits(ParseLimits {
        max_events: 1,
        max_bytes: 1,
    })
    .await;
    let medium = run_with_limits(ParseLimits {
        max_events: 2,
        max_bytes: 512,
    })
    .await;
    let large = run_with_limits(ParseLimits::default()).await;

    assert_eq!(small.0, Some(EffectiveBasis::HumanVerbatim));
    assert_eq!(small, medium);
    assert_eq!(medium, large);
}

#[test]
fn bad_data_fails_only_its_own_source() {
    let bad_data = || StoreError::CorruptData { context: "test" };
    let rejected = contain(|| -> Result<(), _> { Err(bad_data().into()) }).unwrap();
    assert_eq!(rejected, Err("rejected_by_store"));
    let panicked = contain(|| -> Result<(), _> { panic!("expected by the test") }).unwrap();
    assert_eq!(panicked, Err("collector_panicked"));

    // These would fail every other source too.
    let full = StoreError::Io(std::io::ErrorKind::StorageFull.into());
    assert!(contain(|| -> Result<(), _> { Err(full.into()) }).is_err());
    assert!(contain(|| -> Result<(), _> { Err(CollectError::Stopped) }).is_err());
}

#[test]
fn a_panicking_collector_thread_answers_those_who_wait() {
    let shared = Shared {
        state: std::sync::Mutex::default(),
        wake: std::sync::Condvar::new(),
        stop_flag: Arc::default(),
        source_errors: Arc::default(),
        memory_imports: Arc::default(),
    };
    let (waiter, reply) = tokio::sync::oneshot::channel();
    shared.lock_state().pending_scans.push(waiter);
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = StopGuard(&shared);
        panic!("expected by the test")
    }));
    assert!(panicked.is_err());
    assert!(matches!(
        reply.blocking_recv().unwrap(),
        Err(CollectError::Stopped)
    ));
    assert!(shared.lock_state().stopped);
}
