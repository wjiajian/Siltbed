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

fn write_synthetic_claude_transcript(claude_home: &Path, uuid: &str, text: &str) -> PathBuf {
    let dir = claude_home.join("projects/-work-src-test");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{uuid}.jsonl"));
    let line = json!({
        "type": "user",
        "uuid": format!("u-{uuid}"),
        "timestamp": "2026-12-22T09:00:00.000Z",
        "cwd": "/work/src-test",
        "origin": { "kind": "human" },
        "message": { "role": "user", "content": text }
    });
    fs::write(&path, format!("{line}\n")).unwrap();
    path
}

fn write_synthetic_codex_transcript(codex_home: &Path, uuid: &str, text: &str) -> PathBuf {
    let dir = codex_home.join("sessions/2026/12/22");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("rollout-2026-12-22T09-00-00-{uuid}.jsonl"));
    let head = json!({
        "type": "session_meta",
        "timestamp": "2026-12-22T09:00:00.000Z",
        "payload": {
            "id": uuid,
            "cwd": "/work/src-test",
            "originator": "Codex Desktop",
            "thread_source": "user"
        }
    });
    let msg = json!({
        "type": "event_msg",
        "ordinal": 1,
        "timestamp": "2026-12-22T09:00:01.000Z",
        "payload": {
            "type": "item_completed",
            "item": {
                "type": "UserMessage",
                "id": format!("um-{uuid}"),
                "content": [{ "type": "text", "text": text }]
            }
        }
    });
    fs::write(&path, format!("{head}\n{msg}\n")).unwrap();
    path
}

fn write_synthetic_antigravity_transcript(gemini_home: &Path, sid: &str, text: &str) -> PathBuf {
    let dir = gemini_home
        .join("antigravity/brain")
        .join(sid)
        .join(".system_generated/logs");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("transcript_full.jsonl");
    let line = json!({
        "step_index": 0,
        "source": "USER_EXPLICIT",
        "type": "USER_INPUT",
        "status": "DONE",
        "created_at": "2026-12-22T09:00:00.000Z",
        "content": format!("<USER_REQUEST>{text}</USER_REQUEST>")
    });
    fs::write(&path, format!("{line}\n")).unwrap();
    path
}

// The blocking waits below must not stall `scan()`, hence a second worker thread.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disable_between_file_parse_and_write_blocks_ingest_and_reenable_backfills_without_dupes() {
    use siltbed_core::model::SourceProvider;

    let tmp = tempfile::Builder::new()
        .prefix("sbsc1")
        .tempdir_in("/tmp")
        .unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("s"));
    let claude_home = tmp.path().join("c");
    fs::create_dir_all(&claude_home).unwrap();

    // Control check: prove the same transcript format DOES ingest when enabled.
    let control_uuid = "019488a0-0010-7000-8000-000000000001";
    write_synthetic_claude_transcript(&claude_home, control_uuid, "Control enabled message.");

    let truth = TruthStore::open_or_init(&paths).unwrap();
    let (writer, writer_thread) = writer::spawn(truth).unwrap();
    let homes = VendorHomes {
        claude: Some(claude_home.clone()),
        ..VendorHomes::default()
    };
    let (collector, collector_thread) = spawn_with_limits(
        CollectorConfig {
            paths: paths.clone(),
            home: None,
            homes,
            clock: Arc::new(|| 1_700_000_000_000),
        },
        writer.clone(),
        ParseLimits::default(),
    )
    .unwrap();

    let _ = collector.scan().await.unwrap();
    let ro = TruthStore::open_read_only(&paths.store_db()).unwrap();
    assert_eq!(ro.source_stats().unwrap()["claude_code"].events, 1);

    // The control file is older than the race file, so the round reaches it after the disable; a
    // memory file waits at the end of the same round. Neither may be opened any more (§8.3).
    let memory_dir = claude_home.join("projects/-synthetic-unknown/memory");
    fs::create_dir_all(&memory_dir).unwrap();
    fs::write(memory_dir.join("note.md"), "synthetic").unwrap();

    // Add a second Claude transcript and arm the barrier AFTER file parse, BEFORE writer submit.
    let race_uuid = "019488a0-0010-7000-8000-000000000002";
    let race_path =
        write_synthetic_claude_transcript(&claude_home, race_uuid, "Must not land while disabled.");
    let (entered_rx, release_tx) = collector
        .test_hooks()
        .arm_before_ingest_write("claude_code");

    let collector_for_scan = collector.clone();
    let scan_task = tokio::spawn(async move { collector_for_scan.scan().await });

    // Wait deterministically until the collector has finished reading the file and paused.
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("collector paused after reading file");

    // Disable `claude_code` on the writer thread before releasing the collector.
    let settings = writer
        .run(Priority::High, |truth| {
            truth.set_source_setting(
                SourceProvider::ClaudeCode,
                Some(false),
                None,
                1_700_000_001_000,
            )?;
            truth.source_settings()
        })
        .await
        .unwrap();
    collector.notify_settings_changed(&settings, false);

    // Release the collector so it submits the parsed batch to the writer thread.
    let _ = release_tx.send(());
    let race_rep = scan_task.await.unwrap().unwrap();
    assert_eq!(race_rep.batches_ingested, 0);
    assert_eq!(race_rep.source_errors, []);
    assert_eq!(race_rep.sources_scanned, 1);
    assert_eq!(
        race_rep.memory_imports,
        siltbed_core::api::human::MemoryImportSummary::default()
    );

    // Verify NOTHING from the race file landed (no new events, no source cursor row).
    assert_eq!(ro.source_stats().unwrap()["claude_code"].events, 1);
    let race_canon = fs::canonicalize(&race_path).unwrap();
    assert_eq!(
        ro.source_state("claude_code", race_canon.to_str().unwrap())
            .unwrap(),
        None
    );

    // Re-enable and scan: full backfill with zero duplicates on repeated scan.
    let enabled_settings = writer
        .run(Priority::High, |truth| {
            truth.set_source_setting(
                SourceProvider::ClaudeCode,
                Some(true),
                None,
                1_700_000_002_000,
            )?;
            truth.source_settings()
        })
        .await
        .unwrap();
    collector.notify_settings_changed(&enabled_settings, false);

    let backfill_rep = collector.scan().await.unwrap();
    assert_eq!(backfill_rep.batches_ingested, 1);
    assert_eq!(backfill_rep.sources_scanned, 2);
    assert_eq!(backfill_rep.memory_imports.files, 1);
    assert_eq!(ro.source_stats().unwrap()["claude_code"].events, 2);
    assert_eq!(ro.source_stats().unwrap()["claude_code"].sessions, 2);

    let repeat_rep = collector.scan().await.unwrap();
    assert_eq!(repeat_rep.batches_ingested, 0);
    assert_eq!(ro.source_stats().unwrap()["claude_code"].events, 2);
    assert_eq!(ro.source_stats().unwrap()["claude_code"].sessions, 2);

    collector_thread.shut_down();
    writer_thread.shut_down();
}

// The blocking waits below must not stall `scan()`, hence a second worker thread.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disable_while_ingest_job_queued_in_writer_blocks_ingest_and_reenable_backfills() {
    use siltbed_core::model::SourceProvider;

    let tmp = tempfile::Builder::new()
        .prefix("sbsc2")
        .tempdir_in("/tmp")
        .unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("s"));
    let codex_home = tmp.path().join("x");
    fs::create_dir_all(&codex_home).unwrap();

    // Control check: prove the same Codex transcript format ingests when enabled.
    let control_uuid = "019488a0-0020-7000-8000-000000000001";
    write_synthetic_codex_transcript(&codex_home, control_uuid, "Control codex message.");

    let truth = TruthStore::open_or_init(&paths).unwrap();
    let (writer, writer_thread) = writer::spawn(truth).unwrap();
    let homes = VendorHomes {
        codex: Some(codex_home.clone()),
        ..VendorHomes::default()
    };
    let (collector, collector_thread) = spawn_with_limits(
        CollectorConfig {
            paths: paths.clone(),
            home: None,
            homes,
            clock: Arc::new(|| 1_700_000_000_000),
        },
        writer.clone(),
        ParseLimits::default(),
    )
    .unwrap();

    let _ = collector.scan().await.unwrap();
    let ro = TruthStore::open_read_only(&paths.store_db()).unwrap();
    assert_eq!(ro.source_stats().unwrap()["codex"].events, 1);

    // Block the writer thread deterministically with a high-priority barrier job.
    let (writer_entered_tx, writer_entered_rx) = std::sync::mpsc::channel::<()>();
    let (writer_release_tx, writer_release_rx) = std::sync::mpsc::channel::<()>();
    let barrier_rx = writer.enqueue(Priority::High, move |_| {
        let _ = writer_entered_tx.send(());
        let _ = writer_release_rx.recv();
        Ok(())
    });
    writer_entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("writer entered barrier job");

    // Add a new Codex transcript, arm `after_ingest_enqueued`, and trigger a scan.
    let queued_uuid = "019488a0-0020-7000-8000-000000000002";
    write_synthetic_codex_transcript(&codex_home, queued_uuid, "Queued before disable.");
    let enqueued_rx = collector.test_hooks().arm_after_ingest_enqueued("codex");

    let collector_for_scan = collector.clone();
    let scan_task = tokio::spawn(async move { collector_for_scan.scan().await });

    // Wait until the collector's Low-priority ingest job is GUARANTEED to be sitting in queues.low.
    enqueued_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("collector enqueued ingest job into writer");

    // Queue `disable` at High priority while the Low-priority ingest job is still queued, then
    // release the writer barrier so `disable` commits first and the queued ingest job runs after.
    let disable_rx = writer.enqueue(Priority::High, |truth| {
        truth.set_source_setting(SourceProvider::Codex, Some(false), None, 1_700_000_001_000)?;
        truth.source_settings()
    });
    let _ = writer_release_tx.send(());
    barrier_rx.await.unwrap().unwrap();
    let settings = disable_rx.await.unwrap().unwrap();
    collector.notify_settings_changed(&settings, false);

    let race_rep = scan_task.await.unwrap().unwrap();
    assert_eq!(race_rep.batches_ingested, 0);
    assert_eq!(race_rep.source_errors, []);
    assert_eq!(ro.source_stats().unwrap()["codex"].events, 1);
    assert_eq!(
        ro.source_state("codex", &format!("rollout:{queued_uuid}"))
            .unwrap(),
        None
    );

    // Re-enable and scan: full backfill with zero duplicates.
    let enabled_settings = writer
        .run(Priority::High, |truth| {
            truth.set_source_setting(SourceProvider::Codex, Some(true), None, 1_700_000_002_000)?;
            truth.source_settings()
        })
        .await
        .unwrap();
    collector.notify_settings_changed(&enabled_settings, false);

    assert_eq!(collector.scan().await.unwrap().batches_ingested, 1);
    assert_eq!(ro.source_stats().unwrap()["codex"].events, 2);
    assert_eq!(collector.scan().await.unwrap().batches_ingested, 0);
    assert_eq!(ro.source_stats().unwrap()["codex"].events, 2);

    collector_thread.shut_down();
    writer_thread.shut_down();
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn disabled_source_dir_is_unwatched_and_corrupt_table_collects_none_of_three() {
    use siltbed_core::model::SourceProvider;

    let tmp = tempfile::Builder::new()
        .prefix("sbsc3")
        .tempdir_in("/tmp")
        .unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("s"));
    let claude_home = tmp.path().join("c");
    let codex_home = tmp.path().join("x");
    let gemini_home = tmp.path().join("g");
    fs::create_dir_all(&claude_home).unwrap();
    fs::create_dir_all(&codex_home).unwrap();
    fs::create_dir_all(&gemini_home).unwrap();

    // Put one valid transcript in each of the 3 sources.
    write_synthetic_claude_transcript(
        &claude_home,
        "019488a0-0030-7000-8000-000000000001",
        "Claude initial",
    );
    write_synthetic_codex_transcript(
        &codex_home,
        "019488a0-0030-7000-8000-000000000002",
        "Codex initial",
    );
    write_synthetic_antigravity_transcript(&gemini_home, "agy-init-1", "Antigravity initial");

    let truth = TruthStore::open_or_init(&paths).unwrap();
    let (writer, writer_thread) = writer::spawn(truth).unwrap();
    let homes = VendorHomes {
        claude: Some(claude_home.clone()),
        codex: Some(codex_home.clone()),
        gemini: Some(gemini_home.clone()),
        t3: None,
    };
    let (collector, collector_thread) = spawn_with_limits(
        CollectorConfig {
            paths: paths.clone(),
            home: None,
            homes: homes.clone(),
            clock: Arc::new(|| 1_700_000_000_000),
        },
        writer.clone(),
        ParseLimits::default(),
    )
    .unwrap();

    // All three directories are watched initially and all three collect cleanly.
    let canon_claude = fs::canonicalize(&claude_home).unwrap();
    let canon_codex = fs::canonicalize(&codex_home).unwrap();
    let canon_gemini = fs::canonicalize(&gemini_home).unwrap();
    let initial_watched = collector.watched_dirs();
    assert!(initial_watched.contains(&canon_claude));
    assert!(initial_watched.contains(&canon_codex));
    assert!(initial_watched.contains(&canon_gemini));

    let _ = collector.scan().await.unwrap();
    let ro = TruthStore::open_read_only(&paths.store_db()).unwrap();
    let init_stats = ro.source_stats().unwrap();
    assert_eq!(init_stats["claude_code"].events, 1);
    assert_eq!(init_stats["codex"].events, 1);
    assert_eq!(init_stats["antigravity"].events, 1);

    // Disable Claude: its directory is immediately unwatched while the other two stay watched.
    let settings = writer
        .run(Priority::High, |truth| {
            truth.set_source_setting(
                SourceProvider::ClaudeCode,
                Some(false),
                None,
                1_700_000_001_000,
            )?;
            truth.source_settings()
        })
        .await
        .unwrap();
    collector.notify_settings_changed(&settings, false);

    let after_disable_watched = collector.watched_dirs();
    assert!(!after_disable_watched.contains(&canon_claude));
    assert!(after_disable_watched.contains(&canon_codex));
    assert!(after_disable_watched.contains(&canon_gemini));

    collector_thread.shut_down();
    writer_thread.shut_down();

    // Now test corrupt `source_settings` table on a fresh store with the SAME 3 valid files:
    // none of the three providers may be collected, watches are empty, and scan returns an error.
    let paths_corrupt = SiltbedPaths::from_root(tmp.path().join("sc"));
    let truth_c = TruthStore::open_or_init(&paths_corrupt).unwrap();
    drop(truth_c);
    {
        // Drop `source_settings` while user_version remains 5.
        let status = std::process::Command::new("sqlite3")
            .arg(paths_corrupt.store_db())
            .arg("DROP TABLE source_settings;")
            .status()
            .expect("run sqlite3");
        assert!(status.success());
    }
    let truth_c = TruthStore::open_or_init(&paths_corrupt).unwrap();
    let (writer_c, writer_thread_c) = writer::spawn(truth_c).unwrap();
    let (collector_c, collector_thread_c) = spawn_with_limits(
        CollectorConfig {
            paths: paths_corrupt.clone(),
            home: None,
            homes,
            clock: Arc::new(|| 1_700_000_000_000),
        },
        writer_c,
        ParseLimits::default(),
    )
    .unwrap();

    assert!(collector_c.watched_dirs().is_empty());
    assert!(collector_c.scan().await.is_err());
    assert!(collector_c.watched_dirs().is_empty());
    let ro_c = TruthStore::open_read_only(&paths_corrupt.store_db()).unwrap();
    assert!(ro_c.source_stats().unwrap().is_empty());

    collector_thread_c.shut_down();
    writer_thread_c.shut_down();
}

#[test]
fn unknown_provider_lookup_fails_instead_of_falling_back_to_antigravity() {
    assert!(siltbed_adapters::find_source("claude_code").is_some());
    assert!(siltbed_adapters::find_source("codex").is_some());
    assert!(siltbed_adapters::find_source("antigravity").is_some());
    assert!(siltbed_adapters::find_source("unknown_vendor").is_none());
    assert!(siltbed_adapters::find_source("t3").is_none());
}

// Blocking waits below must not stall `scan()`, hence a second worker thread.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::too_many_lines)]
async fn set_dir_and_reset_dir_between_file_parse_and_write_block_old_dir_and_collect_new_dir() {
    use siltbed_core::model::SourceProvider;

    let tmp = tempfile::Builder::new()
        .prefix("sbsd1")
        .tempdir_in("/tmp")
        .unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("s"));
    let old_claude = tmp.path().join("c_old");
    let new_claude = tmp.path().join("c_new");
    fs::create_dir_all(&old_claude).unwrap();
    fs::create_dir_all(&new_claude).unwrap();

    // Positive control: prove transcript AND settled memory file ingest normally from old_claude.
    let control_uuid = "019488a0-0110-7000-8000-000000000001";
    write_synthetic_claude_transcript(&old_claude, control_uuid, "Control old dir message.");
    let clock_ms = Arc::new(std::sync::atomic::AtomicI64::new(
        i64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        )
        .unwrap()
            + 10 * 60 * 1_000,
    ));
    let clock_ref = Arc::clone(&clock_ms);

    let truth = TruthStore::open_or_init(&paths).unwrap();
    let (writer, writer_thread) = writer::spawn(truth).unwrap();
    let homes = VendorHomes {
        claude: Some(old_claude.clone()),
        ..VendorHomes::default()
    };
    let (collector, collector_thread) = spawn_with_limits(
        CollectorConfig {
            paths: paths.clone(),
            home: None,
            homes,
            clock: Arc::new(move || clock_ref.load(std::sync::atomic::Ordering::SeqCst)),
        },
        writer.clone(),
        ParseLimits::default(),
    )
    .unwrap();

    let _ = collector.scan().await.unwrap();
    let ro = TruthStore::open_read_only(&paths.store_db()).unwrap();
    assert_eq!(ro.source_stats().unwrap()["claude_code"].events, 1);

    // Put a settled memory file + a new transcript in `old_claude`, and a distinct transcript in `new_claude`.
    let old_mem_dir = old_claude.join("projects/-work-src-test/memory");
    fs::create_dir_all(&old_mem_dir).unwrap();
    fs::write(
        old_mem_dir.join("old_note.md"),
        "---\nname: old_note\ndescription: Old dir memory\nmetadata:\n  type: feedback\n---\nFrom old dir.\n",
    )
    .unwrap();

    let old_race_uuid = "019488a0-0110-7000-8000-000000000002";
    let old_race_path =
        write_synthetic_claude_transcript(&old_claude, old_race_uuid, "Old dir race message.");
    let new_uuid = "019488a0-0110-7000-8000-000000000003";
    let new_path = write_synthetic_claude_transcript(&new_claude, new_uuid, "New dir message.");

    let (entered_rx, release_tx) = collector
        .test_hooks()
        .arm_before_ingest_write("claude_code");

    let collector_for_scan = collector.clone();
    let scan_task = tokio::spawn(async move { collector_for_scan.scan().await });

    // Wait until the collector finished reading `old_race_path` and paused before writing.
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("collector paused after reading old dir file");

    // Switch Claude to `new_claude` (`set-dir`) BEFORE releasing the collector.
    let new_claude_canon = fs::canonicalize(&new_claude).unwrap();
    let new_dir_str = new_claude_canon.to_str().unwrap().to_owned();
    let new_dir_for_tx = new_dir_str.clone();
    let settings = writer
        .run(Priority::High, move |truth| {
            truth.set_source_setting(
                SourceProvider::ClaudeCode,
                Some(true),
                Some(Some(&new_dir_for_tx)),
                1_700_000_001_000,
            )?;
            truth.source_settings()
        })
        .await
        .unwrap();
    collector.notify_settings_changed(&settings, false);

    // Release the collector: the parsed batch AND old memory file MUST be dropped cleanly.
    let _ = release_tx.send(());
    let race_rep = scan_task.await.unwrap().unwrap();
    assert_eq!(race_rep.batches_ingested, 0);
    assert_eq!(race_rep.source_errors, []);
    assert_eq!(
        race_rep.memory_imports,
        siltbed_core::api::human::MemoryImportSummary::default()
    );
    assert_eq!(ro.source_stats().unwrap()["claude_code"].events, 1);
    let old_race_canon = fs::canonicalize(&old_race_path).unwrap();
    assert_eq!(
        ro.source_state("claude_code", old_race_canon.to_str().unwrap())
            .unwrap(),
        None
    );

    // Next round collects `new_claude` normally; `old_race_path` stays absent.
    let _ = collector.scan().await.unwrap();
    assert_eq!(ro.source_stats().unwrap()["claude_code"].events, 2);
    let new_canon = fs::canonicalize(&new_path).unwrap();
    assert!(
        ro.source_state("claude_code", new_canon.to_str().unwrap())
            .unwrap()
            .is_some()
    );
    assert_eq!(
        ro.source_state("claude_code", old_race_canon.to_str().unwrap())
            .unwrap(),
        None
    );

    // Also prove `reset-dir` mid-round stops the custom directory from ingesting further.
    let custom_race_uuid = "019488a0-0110-7000-8000-000000000004";
    let custom_race_path = write_synthetic_claude_transcript(
        &new_claude,
        custom_race_uuid,
        "Custom dir race before reset.",
    );
    let (entered_rx2, release_tx2) = collector
        .test_hooks()
        .arm_before_ingest_write("claude_code");
    let collector_for_scan2 = collector.clone();
    let scan_task2 = tokio::spawn(async move { collector_for_scan2.scan().await });

    entered_rx2
        .recv_timeout(Duration::from_secs(5))
        .expect("collector paused before writing custom dir file");
    let reset_settings = writer
        .run(Priority::High, |truth| {
            truth.set_source_setting(
                SourceProvider::ClaudeCode,
                Some(true),
                Some(None),
                1_700_000_002_000,
            )?;
            truth.source_settings()
        })
        .await
        .unwrap();
    collector.notify_settings_changed(&reset_settings, false);

    let _ = release_tx2.send(());
    let reset_race_rep = scan_task2.await.unwrap().unwrap();
    assert_eq!(reset_race_rep.batches_ingested, 0);
    assert_eq!(reset_race_rep.source_errors, []);
    let custom_race_canon = fs::canonicalize(&custom_race_path).unwrap();
    assert_eq!(
        ro.source_state("claude_code", custom_race_canon.to_str().unwrap())
            .unwrap(),
        None
    );
    assert_eq!(ro.source_stats().unwrap()["claude_code"].events, 2);

    // Subsequent scan collects the default directory (`old_race_path` + `old_note.md`).
    let _ = collector.scan().await.unwrap();
    assert_eq!(ro.source_stats().unwrap()["claude_code"].events, 3);
    assert_eq!(ro.store_status().unwrap().pending_reviews, 1);
    assert!(
        ro.source_state("claude_code", old_race_canon.to_str().unwrap())
            .unwrap()
            .is_some()
    );
    assert_eq!(
        ro.source_state("claude_code", custom_race_canon.to_str().unwrap())
            .unwrap(),
        None
    );

    collector_thread.shut_down();
    writer_thread.shut_down();
}

// Blocking waits below must not stall `scan()`, hence a second worker thread.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn set_dir_while_ingest_job_queued_in_writer_blocks_old_dir_and_collects_new_dir() {
    use siltbed_core::model::SourceProvider;

    let tmp = tempfile::Builder::new()
        .prefix("sbsd2")
        .tempdir_in("/tmp")
        .unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("s"));
    let old_codex = tmp.path().join("x_old");
    let new_codex = tmp.path().join("x_new");
    fs::create_dir_all(&old_codex).unwrap();
    fs::create_dir_all(&new_codex).unwrap();

    // Positive control: Codex transcript ingests normally from old_codex.
    let control_uuid = "019488a0-0120-7000-8000-000000000001";
    write_synthetic_codex_transcript(&old_codex, control_uuid, "Control codex old dir.");

    let truth = TruthStore::open_or_init(&paths).unwrap();
    let (writer, writer_thread) = writer::spawn(truth).unwrap();
    let homes = VendorHomes {
        codex: Some(old_codex.clone()),
        ..VendorHomes::default()
    };
    let (collector, collector_thread) = spawn_with_limits(
        CollectorConfig {
            paths: paths.clone(),
            home: None,
            homes,
            clock: Arc::new(|| 1_700_000_000_000),
        },
        writer.clone(),
        ParseLimits::default(),
    )
    .unwrap();

    let _ = collector.scan().await.unwrap();
    let ro = TruthStore::open_read_only(&paths.store_db()).unwrap();
    assert_eq!(ro.source_stats().unwrap()["codex"].events, 1);

    // Hold the writer thread on a High-priority barrier job.
    let (writer_entered_tx, writer_entered_rx) = std::sync::mpsc::channel::<()>();
    let (writer_release_tx, writer_release_rx) = std::sync::mpsc::channel::<()>();
    let barrier_rx = writer.enqueue(Priority::High, move |_| {
        let _ = writer_entered_tx.send(());
        let _ = writer_release_rx.recv();
        Ok(())
    });
    writer_entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("writer entered barrier job");

    // Add one queued old-dir file and one new-dir file.
    let old_queued_uuid = "019488a0-0120-7000-8000-000000000002";
    write_synthetic_codex_transcript(
        &old_codex,
        old_queued_uuid,
        "Old dir queued before set-dir.",
    );
    let new_dir_uuid = "019488a0-0120-7000-8000-000000000003";
    write_synthetic_codex_transcript(&new_codex, new_dir_uuid, "New dir codex message.");

    let enqueued_rx = collector.test_hooks().arm_after_ingest_enqueued("codex");
    let collector_for_scan = collector.clone();
    let scan_task = tokio::spawn(async move { collector_for_scan.scan().await });

    // Wait until the Low-priority old-dir ingest job is guaranteed queued in writer.
    enqueued_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("collector enqueued old-dir ingest job");

    // Queue `set-dir` at High priority while the Low-priority old-dir ingest job is waiting,
    // then release the barrier so `set-dir` commits before the queued ingest job executes.
    let new_codex_canon = fs::canonicalize(&new_codex).unwrap();
    let new_dir_for_tx = new_codex_canon.to_str().unwrap().to_owned();
    let set_dir_rx = writer.enqueue(Priority::High, move |truth| {
        truth.set_source_setting(
            SourceProvider::Codex,
            Some(true),
            Some(Some(&new_dir_for_tx)),
            1_700_000_001_000,
        )?;
        truth.source_settings()
    });
    let _ = writer_release_tx.send(());
    barrier_rx.await.unwrap().unwrap();
    let settings = set_dir_rx.await.unwrap().unwrap();
    collector.notify_settings_changed(&settings, false);

    let race_rep = scan_task.await.unwrap().unwrap();
    assert_eq!(race_rep.batches_ingested, 0);
    assert_eq!(race_rep.source_errors, []);
    assert_eq!(ro.source_stats().unwrap()["codex"].events, 1);
    assert_eq!(
        ro.source_state("codex", &format!("rollout:{old_queued_uuid}"))
            .unwrap(),
        None
    );

    // Subsequent scan collects `new_codex`, while `old_queued_uuid` never lands.
    let _ = collector.scan().await.unwrap();
    assert_eq!(ro.source_stats().unwrap()["codex"].events, 2);
    assert_eq!(
        ro.source_state("codex", &format!("rollout:{old_queued_uuid}"))
            .unwrap(),
        None
    );
    assert!(
        ro.source_state("codex", &format!("rollout:{new_dir_uuid}"))
            .unwrap()
            .is_some()
    );

    collector_thread.shut_down();
    writer_thread.shut_down();
}

// Blocking waits below must not stall `scan()`, hence a second worker thread.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sync_watches_does_not_reattach_disabled_dir_after_concurrent_notify() {
    use siltbed_core::model::SourceProvider;

    let tmp = tempfile::Builder::new()
        .prefix("sbsw1")
        .tempdir_in("/tmp")
        .unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("s"));
    let claude_home = tmp.path().join("c");
    let codex_home = tmp.path().join("x");
    fs::create_dir_all(&claude_home).unwrap();
    fs::create_dir_all(&codex_home).unwrap();

    let truth = TruthStore::open_or_init(&paths).unwrap();
    let (writer, writer_thread) = writer::spawn(truth).unwrap();
    let homes = VendorHomes {
        claude: Some(claude_home.clone()),
        codex: Some(codex_home.clone()),
        ..VendorHomes::default()
    };
    let (collector, collector_thread) = spawn_with_limits(
        CollectorConfig {
            paths: paths.clone(),
            home: None,
            homes,
            clock: Arc::new(|| 1_700_000_000_000),
        },
        writer.clone(),
        ParseLimits::default(),
    )
    .unwrap();

    let canon_claude = fs::canonicalize(&claude_home).unwrap();
    let canon_codex = fs::canonicalize(&codex_home).unwrap();
    // Drain the initial auto-round so the barrier catches `scan_task` itself with no second round.
    let _ = collector.scan().await.unwrap();
    // Positive control: both directories are initially watched.
    assert!(collector.watched_dirs().contains(&canon_claude));
    assert!(collector.watched_dirs().contains(&canon_codex));

    // Pause `sync_watches_from_truth` right after reading the old enabled settings.
    let (entered_rx, release_tx) = collector.test_hooks().arm_after_sync_settings_read();
    let collector_for_scan = collector.clone();
    let scan_task = tokio::spawn(async move { collector_for_scan.scan().await });

    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("collector paused after reading settings in sync_watches_from_truth");

    // Disable Claude Code in store.db and invoke `notify_settings_changed` concurrently.
    let disabled_settings = writer
        .run(Priority::High, |truth| {
            truth.set_source_setting(
                SourceProvider::ClaudeCode,
                Some(false),
                None,
                1_700_000_001_000,
            )?;
            truth.source_settings()
        })
        .await
        .unwrap();

    let (notify_done_tx, notify_done_rx) = std::sync::mpsc::channel();
    let collector_for_notify = collector.clone();
    let notify_thread = std::thread::spawn(move || {
        collector_for_notify.notify_settings_changed(&disabled_settings, false);
        let _ = notify_done_tx.send(());
    });

    // Without the watcher lock held across read+update, `notify_settings_changed` finishes here
    // and then the released `sync_watches_from_truth` overwrites it with the stale watches.
    // With the fix, `notify_settings_changed` blocks on the watcher lock until release, then wins.
    let notified_early = notify_done_rx
        .recv_timeout(Duration::from_millis(150))
        .is_ok();

    let _ = release_tx.send(());
    if !notified_early {
        notify_done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("notify_settings_changed completed after watcher lock released");
    }
    notify_thread.join().unwrap();
    let _ = scan_task.await.unwrap().unwrap();

    let final_watched = collector.watched_dirs();
    assert!(
        !final_watched.contains(&canon_claude),
        "stale settings in sync_watches_from_truth re-attached disabled claude dir: {final_watched:?}"
    );
    assert!(final_watched.contains(&canon_codex));

    collector_thread.shut_down();
    writer_thread.shut_down();
}

#[tokio::test]
async fn collector_fails_closed_when_stored_root_dir_is_relative() {
    let tmp = tempfile::Builder::new()
        .prefix("sbsrel")
        .tempdir_in("/tmp")
        .unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("s"));
    let claude_home = tmp.path().join("c");
    let codex_home = tmp.path().join("x");
    let gemini_home = tmp.path().join("g");
    fs::create_dir_all(&claude_home).unwrap();
    fs::create_dir_all(&codex_home).unwrap();
    fs::create_dir_all(&gemini_home).unwrap();

    write_synthetic_claude_transcript(
        &claude_home,
        "019488a0-0150-7000-8000-000000000001",
        "Claude must not collect on corrupt relative root_dir",
    );
    write_synthetic_codex_transcript(
        &codex_home,
        "019488a0-0150-7000-8000-000000000002",
        "Codex must not collect on corrupt relative root_dir",
    );
    write_synthetic_antigravity_transcript(
        &gemini_home,
        "agy-rel-1",
        "Agy must not collect on corrupt relative root_dir",
    );

    let truth = TruthStore::open_or_init(&paths).unwrap();
    drop(truth);
    let status = std::process::Command::new("sqlite3")
        .arg(paths.store_db())
        .arg(
            "INSERT INTO source_settings(provider, enabled, root_dir, updated_at)
             VALUES ('claude_code', 1, 'relative/claude', 10);",
        )
        .status()
        .expect("run sqlite3");
    assert!(status.success());

    let truth = TruthStore::open_or_init(&paths).unwrap();
    let (writer, writer_thread) = writer::spawn(truth).unwrap();
    let (collector, collector_thread) = spawn_with_limits(
        CollectorConfig {
            paths: paths.clone(),
            home: None,
            homes: VendorHomes {
                claude: Some(claude_home),
                codex: Some(codex_home),
                gemini: Some(gemini_home),
                t3: None,
            },
            clock: Arc::new(|| 1_700_000_000_000),
        },
        writer,
        ParseLimits::default(),
    )
    .unwrap();

    assert!(collector.watched_dirs().is_empty());
    assert!(collector.scan().await.is_err());
    let ro = TruthStore::open_read_only(&paths.store_db()).unwrap();
    assert!(ro.source_stats().unwrap().is_empty());

    collector_thread.shut_down();
    writer_thread.shut_down();
}

#[tokio::test]
async fn collector_antigravity_default_and_custom_dir_do_not_cross_scan_layouts() {
    use siltbed_core::model::SourceProvider;

    let tmp = tempfile::Builder::new()
        .prefix("sbsag")
        .tempdir_in("/tmp")
        .unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("s"));
    let gemini_home = tmp.path().join("g");
    let t3_home = tmp.path().join("t3");
    let custom_agy = tmp.path().join("custom_agy");
    fs::create_dir_all(&gemini_home).unwrap();
    fs::create_dir_all(&t3_home).unwrap();
    fs::create_dir_all(&custom_agy).unwrap();

    let write_agy_at = |logs_dir: PathBuf, text: &str| {
        fs::create_dir_all(&logs_dir).unwrap();
        let line = json!({
            "step_index": 0,
            "source": "USER_EXPLICIT",
            "type": "USER_INPUT",
            "status": "DONE",
            "created_at": "2026-12-22T09:00:00.000Z",
            "content": format!("<USER_REQUEST>{text}</USER_REQUEST>")
        });
        fs::write(logs_dir.join("transcript_full.jsonl"), format!("{line}\n")).unwrap();
    };

    // Valid default-dir layouts (positive controls).
    let g_ok = gemini_home.join("antigravity/brain/g-ok/.system_generated/logs");
    let t3_ok = t3_home.join(
        "userdata/providers/antigravity/inst1/antigravity-acp/brain/t3-ok/.system_generated/logs",
    );
    write_agy_at(g_ok.clone(), "Gemini direct ok");
    write_agy_at(t3_ok.clone(), "T3 hosted ok");

    // Misplaced cross-layouts that must NEVER be collected.
    let g_wrong = gemini_home.join(
        "userdata/providers/antigravity/inst1/antigravity-acp/brain/g-wrong/.system_generated/logs",
    );
    let t3_wrong = t3_home.join("antigravity/brain/t3-wrong/.system_generated/logs");
    write_agy_at(g_wrong.clone(), "Misplaced T3 layout inside gemini");
    write_agy_at(t3_wrong.clone(), "Misplaced gemini layout inside t3");

    let truth = TruthStore::open_or_init(&paths).unwrap();
    let (writer, writer_thread) = writer::spawn(truth).unwrap();
    let (collector, collector_thread) = spawn_with_limits(
        CollectorConfig {
            paths: paths.clone(),
            home: None,
            homes: VendorHomes {
                gemini: Some(gemini_home),
                t3: Some(t3_home.clone()),
                ..VendorHomes::default()
            },
            clock: Arc::new(|| 1_700_000_000_000),
        },
        writer.clone(),
        ParseLimits::default(),
    )
    .unwrap();

    let _ = collector.scan().await.unwrap();
    let ro = TruthStore::open_read_only(&paths.store_db()).unwrap();
    let state_of = |dir: &Path| {
        let p = fs::canonicalize(dir.join("transcript_full.jsonl")).unwrap();
        ro.source_state("antigravity", p.to_str().unwrap()).unwrap()
    };
    assert_eq!(ro.source_stats().unwrap()["antigravity"].sessions, 2);
    assert_eq!(ro.source_stats().unwrap()["antigravity"].events, 2);
    assert!(state_of(&g_ok).is_some());
    assert!(state_of(&t3_ok).is_some());
    assert!(state_of(&g_wrong).is_none());
    assert!(state_of(&t3_wrong).is_none());

    // Switch Antigravity to custom_agy first, then add custom-ok and a new T3-hosted session:
    // custom-ok MUST ingest while T3 must NOT be scanned.
    let custom_str = fs::canonicalize(&custom_agy)
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let settings = writer
        .run(Priority::High, move |truth| {
            truth.set_source_setting(
                SourceProvider::Antigravity,
                Some(true),
                Some(Some(&custom_str)),
                1_700_000_001_000,
            )?;
            truth.source_settings()
        })
        .await
        .unwrap();
    collector.notify_settings_changed(&settings, false);

    let custom_ok = custom_agy.join("antigravity/brain/custom-ok/.system_generated/logs");
    let t3_ignored = t3_home.join(
        "userdata/providers/antigravity/inst2/antigravity-acp/brain/t3-ignored/.system_generated/logs",
    );
    write_agy_at(custom_ok.clone(), "Custom dir ok");
    write_agy_at(t3_ignored.clone(), "T3 must be ignored when custom dir set");

    let _ = collector.scan().await.unwrap();
    assert_eq!(ro.source_stats().unwrap()["antigravity"].sessions, 3);
    assert_eq!(ro.source_stats().unwrap()["antigravity"].events, 3);
    assert!(state_of(&custom_ok).is_some());
    assert!(state_of(&t3_ignored).is_none());

    collector_thread.shut_down();
    writer_thread.shut_down();
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn collector_ignores_reflect_run_dir_sessions_across_claude_codex_symlinks_private_and_late_cwd()
 {
    use std::os::unix::fs::symlink;
    use std::sync::Mutex;

    use siltbed_core::reflect::ReflectEngineKind;

    use super::{ReflectCollectorHooks, spawn_with_reflect_hooks};

    let tmp = tempfile::Builder::new()
        .prefix("sbcolref")
        .tempdir_in("/tmp")
        .unwrap();

    // Put Siltbed root under a symlinked parent directory to verify symlink + macOS `/private` matching.
    let real_parent = tmp.path().join("real-parent");
    let link_parent = tmp.path().join("link-parent");
    let real_root = real_parent.join("s");
    fs::create_dir_all(&real_root).unwrap();
    symlink(&real_parent, &link_parent).unwrap();

    // Also directly verify a symlinked root itself matches via `is_cwd_inside_reflect_run_dir_path`.
    let direct_link_root = tmp.path().join("direct-link-root");
    symlink(&real_root, &direct_link_root).unwrap();
    assert!(siltbed_store::is_cwd_inside_reflect_run_dir_path(
        &fs::canonicalize(&real_root)
            .unwrap()
            .join("run/reflect/r-0123456789abcdef/cwd")
            .to_string_lossy(),
        &direct_link_root.join("run/reflect").to_string_lossy(),
    ));

    let paths = SiltbedPaths::from_root(link_parent.join("s"));
    let truth = TruthStore::open_or_init_at(&paths, 1_700_000_000_000).unwrap();
    let (writer, writer_thread) = writer::spawn(truth).unwrap();

    let claude_root = tmp.path().join("claude");
    let codex_root = tmp.path().join("codex");
    let claude_proj = claude_root.join("projects/p-reflect");
    let codex_day = codex_root.join("sessions/2026/12/31");
    fs::create_dir_all(&claude_proj).unwrap();
    fs::create_dir_all(&codex_day).unwrap();

    let canon_reflect_dir = fs::canonicalize(&real_root).unwrap().join("run/reflect");
    let canon_reflect_str = canon_reflect_dir.to_string_lossy().into_owned();
    let non_private_reflect = canon_reflect_str
        .strip_prefix("/private")
        .unwrap_or(&canon_reflect_str)
        .to_owned();
    let link_reflect_str = paths.reflect_run_dir().to_string_lossy().into_owned();

    // 1. Claude Code: cwd via canonical `/private/...` on line 1 -> MUST be ignored.
    let claude_uuid_1 = "11111111-1111-4111-8111-111111111111";
    fs::write(
        claude_proj.join(format!("{claude_uuid_1}.jsonl")),
        format!(
            "{}\n",
            json!({
                "type": "user",
                "uuid": "c1-u1",
                "timestamp": "2026-12-31T01:00:00Z",
                "cwd": format!("{canon_reflect_str}/r-0123456789abcdef/cwd"),
                "message": {"role": "user", "content": "LEAKED_CLAUDE_LINE1"}
            })
        ),
    )
    .unwrap();

    // 2. Claude Code: cwd appears AFTER line 1 (past head scan > 100 lines, via non-`/private` path)
    // -> MUST be completely ignored (zero partial ingest).
    let claude_uuid_2 = "22222222-2222-4222-8222-222222222222";
    let mut late_claude = String::new();
    for i in 0..105 {
        use std::fmt::Write as _;
        let _ = writeln!(
            late_claude,
            "{}",
            json!({
                "type": "user",
                "uuid": format!("c2-u{i}"),
                "timestamp": "2026-12-31T01:01:00Z",
                "message": {"role": "user", "content": format!("LEAKED_CLAUDE_LATE_{i}")}
            })
        );
    }
    {
        use std::fmt::Write as _;
        let _ = writeln!(
            late_claude,
            "{}",
            json!({
                "type": "user",
                "uuid": "c2-u-final",
                "timestamp": "2026-12-31T01:02:00Z",
                "cwd": format!("{non_private_reflect}/r-fedcba9876543210/cwd"),
                "message": {"role": "user", "content": "LEAKED_CLAUDE_LATE_FINAL"}
            })
        );
    }
    fs::write(
        claude_proj.join(format!("{claude_uuid_2}.jsonl")),
        late_claude,
    )
    .unwrap();

    // 3. Claude Code: sibling path `<root>/run/reflect-other/cwd` -> MUST NOT be ignored!
    let claude_uuid_ok = "33333333-3333-4333-8333-333333333333";
    fs::write(
        claude_proj.join(format!("{claude_uuid_ok}.jsonl")),
        format!(
            "{}\n",
            json!({
                "type": "user",
                "uuid": "c3-ok",
                "timestamp": "2026-12-31T01:03:00Z",
                "cwd": format!("{link_reflect_str}-other/cwd"),
                "message": {"role": "user", "content": "LEGIT_SIBLING_SESSION"}
            })
        ),
    )
    .unwrap();

    // 4. Codex: cwd on line 2 (`turn_context` after line 1 `event_msg`), via symlinked root -> MUST be ignored.
    let codex_uuid_1 = "44444444-4444-4444-8444-444444444444";
    let codex_late = format!(
        "{}\n{}\n",
        json!({
            "type": "event_msg",
            "ordinal": 1,
            "timestamp": "2026-12-31T01:04:00Z",
            "payload": {
                "type": "item_completed",
                "item": {
                    "type": "UserMessage",
                    "id": "codex-m1",
                    "content": [{"type": "input_text", "text": "LEAKED_CODEX_BEFORE_CWD"}]
                }
            }
        }),
        json!({
            "type": "turn_context",
            "payload": {
                "cwd": format!("{link_reflect_str}/r-aaaaaaaaaaaaaaaa/cwd")
            }
        }),
    );
    fs::write(
        codex_day.join(format!("rollout-2026-12-31T01-04-00-{codex_uuid_1}.jsonl")),
        codex_late,
    )
    .unwrap();

    // 5. Codex: `session_meta` on line 1 with canonical `/private` cwd -> MUST be ignored.
    let codex_uuid_2 = "55555555-5555-4555-8555-555555555555";
    let codex_head = format!(
        "{}\n{}\n",
        json!({
            "type": "session_meta",
            "payload": {
                "id": codex_uuid_2,
                "cwd": format!("{canon_reflect_str}/r-bbbbbbbbbbbbbbbb/cwd")
            }
        }),
        json!({
            "type": "event_msg",
            "ordinal": 1,
            "timestamp": "2026-12-31T01:05:00Z",
            "payload": {
                "type": "item_completed",
                "item": {
                    "type": "UserMessage",
                    "id": "codex-m2",
                    "content": [{"type": "input_text", "text": "LEAKED_CODEX_LINE1"}]
                }
            }
        }),
    );
    fs::write(
        codex_day.join(format!("rollout-2026-12-31T01-05-00-{codex_uuid_2}.jsonl")),
        codex_head,
    )
    .unwrap();

    let leaked_events: Arc<Mutex<Vec<ReflectEngineKind>>> = Arc::new(Mutex::new(Vec::new()));
    let leaked_cb_ref = Arc::clone(&leaked_events);
    let round_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let round_cb_ref = Arc::clone(&round_count);

    let (collector, collector_thread) = spawn_with_reflect_hooks(
        CollectorConfig {
            paths: paths.clone(),
            home: None,
            homes: VendorHomes {
                claude: Some(claude_root.clone()),
                codex: Some(codex_root.clone()),
                gemini: None,
                t3: None,
            },
            clock: Arc::new(|| 1_700_000_010_000),
        },
        writer.clone(),
        ReflectCollectorHooks {
            on_round_end: Some(Arc::new(move || {
                round_cb_ref.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            })),
            on_session_left_behind: Some(Arc::new(move |kind| {
                leaked_cb_ref.lock().unwrap().push(kind);
            })),
        },
    )
    .unwrap();

    // Round 1: scans all 5 files; 4 leaked ignored, 1 sibling ingested.
    let report1 = tokio::time::timeout(Duration::from_secs(15), collector.scan())
        .await
        .expect("scan 1 timed out")
        .unwrap();
    assert!(
        report1.source_errors.is_empty(),
        "ignored reflect transcripts must never enter source_errors: {:?}",
        report1.source_errors
    );

    let ro = TruthStore::open_read_only(&paths.store_db()).unwrap();
    let status = ro.store_status().unwrap();
    assert_eq!(
        status.sessions, 1,
        "only the legit sibling session should be stored"
    );
    assert_eq!(
        status.events, 1,
        "only the legit sibling event should be stored"
    );
    assert_eq!(
        status.sources, 5,
        "all 5 sources should advance their cursor in sources"
    );
    let projects = ro.list_projects().unwrap();
    assert_eq!(
        projects.len(),
        1,
        "no project may be created for ignored reflect dirs"
    );

    let leaks_after_r1 = leaked_events.lock().unwrap().clone();
    assert_eq!(
        leaks_after_r1
            .iter()
            .filter(|&&k| k == ReflectEngineKind::ClaudeCode)
            .count(),
        2
    );
    assert_eq!(
        leaks_after_r1
            .iter()
            .filter(|&&k| k == ReflectEngineKind::Codex)
            .count(),
        2
    );
    assert!(round_count.load(std::sync::atomic::Ordering::SeqCst) >= 1);

    // Round 2: files unchanged -> skipped via stored cursor/file sig, ZERO extra pause notifications!
    let report2 = tokio::time::timeout(Duration::from_secs(15), collector.scan())
        .await
        .expect("scan 2 timed out")
        .unwrap();
    assert_eq!(report2.source_errors, Vec::new());
    assert_eq!(
        leaked_events.lock().unwrap().len(),
        leaks_after_r1.len(),
        "second round must not re-read or re-notify for already-ignored files"
    );

    collector_thread.shut_down();
    writer_thread.shut_down();

    // Simulate daemon restart: pre-existing ignored files on disk must NOT trigger pause again!
    let leaks_after_restart: Arc<Mutex<Vec<ReflectEngineKind>>> = Arc::new(Mutex::new(Vec::new()));
    let leaks_restart_ref = Arc::clone(&leaks_after_restart);
    let truth2 = TruthStore::open_or_init_at(&paths, 1_700_000_020_000).unwrap();
    let (writer2, writer_thread2) = writer::spawn(truth2).unwrap();
    let (collector2, collector_thread2) = spawn_with_reflect_hooks(
        CollectorConfig {
            paths: paths.clone(),
            home: None,
            homes: VendorHomes {
                claude: Some(claude_root),
                codex: Some(codex_root),
                gemini: None,
                t3: None,
            },
            clock: Arc::new(|| 1_700_000_020_000),
        },
        writer2.clone(),
        ReflectCollectorHooks {
            on_round_end: None,
            on_session_left_behind: Some(Arc::new(move |kind| {
                leaks_restart_ref.lock().unwrap().push(kind);
            })),
        },
    )
    .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(15), collector2.scan())
        .await
        .expect("scan after restart timed out")
        .unwrap();
    assert!(
        leaks_after_restart.lock().unwrap().is_empty(),
        "pre-existing ignored files must pause at most once across restarts"
    );
    collector_thread2.shut_down();
    writer_thread2.shut_down();
}
