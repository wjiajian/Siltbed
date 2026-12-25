//! Integration tests for the M4 collector thread (`siltbed_daemon::collect`, §3.13).
//!
//! All vendor homes, T3 databases, and Siltbed stores live strictly inside `TempDir`.

use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, Instant};

use serde_json::json;
use siltbed_adapters::VendorHomes;
use siltbed_core::ids::ProjectId;
use siltbed_core::ingest::{NormalizedEvent, SourceCursor, derive_session_id};
use siltbed_core::model::{
    AuthorKind, Category, EffectiveBasis, Lifecycle, OriginKind, ProjectKind, Scope, Stance,
    TranscriptRole,
};
use siltbed_core::paths::SiltbedPaths;
use siltbed_core::recall::{RecallLayer, RecallProjectFilter};
use siltbed_core::trust::WriteActor;
use siltbed_daemon::clock::Clock;
use siltbed_daemon::collect::{self, CollectError, CollectorConfig};
use siltbed_daemon::writer::{self, Priority, WriterHandle};
use siltbed_store::{
    BootstrapQuery, EnsureProjectOutcome, IndexStore, IngestBatch, IngestOutcome, ProjectIdentity,
    RecallHitItem, RecallOutcome, RecallRequest, RememberOutcome, RememberRequest, SessionInput,
    SourceFile, TruthStore, recall,
};
use tempfile::TempDir;

const CLAUDE_FIXTURE: &str = include_str!("../../../fixtures/claude/normal_multi_turn.jsonl");
const CODEX_FIXTURE: &str = include_str!(
    "../../../fixtures/codex/rollout-2026-12-22T09-00-00-019488a0-0001-7000-8000-000000000001.jsonl"
);
const ANTIGRAVITY_FIXTURE: &str =
    include_str!("../../../fixtures/antigravity/multi_turn_full.jsonl");

const PHRASE: &str = "Always run unit tests before committing.";

const T3_SCHEMA_SQL: &str = "
PRAGMA journal_mode = WAL;
CREATE TABLE projection_projects (
    project_id TEXT PRIMARY KEY,
    title TEXT NOT NULL,
    workspace_root TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    deleted_at TEXT
);
CREATE TABLE orchestration_v2_projection_threads (
    thread_id TEXT PRIMARY KEY,
    project_id TEXT NOT NULL,
    title TEXT NOT NULL,
    active_provider_thread_id TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    archived_at TEXT,
    deleted_at TEXT,
    payload_json TEXT NOT NULL
);
CREATE TABLE orchestration_v2_projection_provider_threads (
    provider_thread_id TEXT PRIMARY KEY,
    thread_id TEXT,
    driver TEXT,
    status TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    payload_json TEXT NOT NULL
);
CREATE TABLE orchestration_v2_projection_messages (
    message_id TEXT PRIMARY KEY,
    thread_id TEXT NOT NULL,
    role TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    payload_json TEXT NOT NULL
);
CREATE INDEX orchestration_v2_projection_messages_thread_created_idx
    ON orchestration_v2_projection_messages(thread_id, created_at, message_id);
";

struct TestClock {
    now_ms: Arc<AtomicI64>,
}

impl TestClock {
    fn new(initial_ms: i64) -> Self {
        Self {
            now_ms: Arc::new(AtomicI64::new(initial_ms)),
        }
    }

    fn clock(&self) -> Clock {
        let now = Arc::clone(&self.now_ms);
        Arc::new(move || now.load(Ordering::SeqCst))
    }

    fn advance_ms(&self, delta_ms: i64) -> i64 {
        self.now_ms.fetch_add(delta_ms, Ordering::SeqCst) + delta_ms
    }

    fn get(&self) -> i64 {
        self.now_ms.load(Ordering::SeqCst)
    }
}

fn sqlite_exec(db_path: &Path, sql: &str) {
    let output = Command::new("sqlite3")
        .arg(db_path)
        .arg(sql)
        .output()
        .expect("run sqlite3 CLI");
    assert!(
        output.status.success(),
        "sqlite3 failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn sqlite_query_ro(db_path: &Path, sql: &str) -> String {
    let output = Command::new("sqlite3")
        .arg("-readonly")
        .arg(db_path)
        .arg(sql)
        .output()
        .expect("run sqlite3 -readonly");
    assert!(
        output.status.success(),
        "sqlite3 -readonly failed: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("utf-8 sqlite3 output")
}

fn sql_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn init_t3_db(t3_home: &Path) -> PathBuf {
    let db_path = t3_home.join("userdata").join("statev2.sqlite");
    fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    sqlite_exec(&db_path, T3_SCHEMA_SQL);
    db_path
}

fn insert_t3_project(db: &Path, project_id: &str, workspace_root: &str) {
    let sql = format!(
        "INSERT OR REPLACE INTO projection_projects(project_id, title, workspace_root, created_at, updated_at)
         VALUES ({}, {}, {}, '2026-12-22T00:00:00.000Z', '2026-12-22T00:00:00.000Z');",
        sql_quote(project_id),
        sql_quote(project_id),
        sql_quote(workspace_root),
    );
    sqlite_exec(db, &sql);
}

fn insert_t3_thread(
    db: &Path,
    thread_id: &str,
    project_id: &str,
    title: &str,
    active_run: &str,
    lineage_json: &str,
) {
    let sql = format!(
        "INSERT OR REPLACE INTO orchestration_v2_projection_threads(
            thread_id, project_id, title, active_provider_thread_id, created_at, updated_at, payload_json
         ) VALUES ({}, {}, {}, {}, '2026-12-22T09:00:00.000Z', '2026-12-22T09:00:00.000Z', {});",
        sql_quote(thread_id),
        sql_quote(project_id),
        sql_quote(title),
        sql_quote(active_run),
        sql_quote(lineage_json),
    );
    sqlite_exec(db, &sql);
}

fn insert_t3_provider_thread(
    db: &Path,
    provider_thread_id: &str,
    thread_id: &str,
    driver: &str,
    native_id: &str,
) {
    let payload = json!({
        "nativeThreadRef": {
            "driver": driver,
            "nativeId": native_id,
            "strength": "strong"
        }
    })
    .to_string();
    let sql = format!(
        "INSERT OR REPLACE INTO orchestration_v2_projection_provider_threads(
            provider_thread_id, thread_id, driver, status, updated_at, payload_json
         ) VALUES ({}, {}, {}, 'active', '2026-12-22T09:00:00.000Z', {});",
        sql_quote(provider_thread_id),
        sql_quote(thread_id),
        sql_quote(driver),
        sql_quote(&payload),
    );
    sqlite_exec(db, &sql);
}

fn insert_t3_message(
    db: &Path,
    message_id: &str,
    thread_id: &str,
    created_at: &str,
    created_by: &str,
    creation_source: &str,
    text: &str,
) {
    let payload = json!({
        "createdBy": created_by,
        "creationSource": creation_source,
        "text": text
    })
    .to_string();
    let sql = format!(
        "INSERT OR REPLACE INTO orchestration_v2_projection_messages(
            message_id, thread_id, role, created_at, updated_at, payload_json
         ) VALUES ({}, {}, 'user', {}, {}, {});",
        sql_quote(message_id),
        sql_quote(thread_id),
        sql_quote(created_at),
        sql_quote(created_at),
        sql_quote(&payload),
    );
    sqlite_exec(db, &sql);
}

/// Holds an active `BEGIN EXCLUSIVE` transaction on a SQLite DB until dropped.
struct SqliteExclusiveLock {
    child: Child,
}

impl SqliteExclusiveLock {
    fn acquire(db_path: &Path) -> Self {
        let mut child = Command::new("sqlite3")
            .arg(db_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn sqlite3 lock holder");
        {
            let stdin = child.stdin.as_mut().unwrap();
            // Switch out of WAL so `BEGIN EXCLUSIVE` blocks read-only connections with SQLITE_BUSY.
            writeln!(stdin, "PRAGMA journal_mode = DELETE;").unwrap();
            writeln!(stdin, "BEGIN EXCLUSIVE;").unwrap();
            writeln!(stdin, "SELECT 'LOCKED';").unwrap();
            stdin.flush().unwrap();
        }
        let mut reader = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        loop {
            line.clear();
            let n = reader.read_line(&mut line).unwrap();
            assert!(n > 0, "sqlite3 exited before locking");
            if line.trim() == "LOCKED" {
                break;
            }
        }
        Self { child }
    }
}

impl Drop for SqliteExclusiveLock {
    fn drop(&mut self) {
        if let Some(stdin) = self.child.stdin.as_mut() {
            let _ = writeln!(stdin, "ROLLBACK;");
            let _ = writeln!(stdin, ".quit");
            let _ = stdin.flush();
        }
        let _ = self.child.wait();
    }
}

/// Snapshot proving zero SQLite writes: captures both full table rows and disk file `(len, mtime)`
/// for `store.db` and `store.db-wal`.
#[derive(Debug, PartialEq, Eq)]
struct StoreWriteFingerprint {
    main_meta: Option<(u64, i64)>,
    wal_meta: Option<(u64, i64)>,
    full_dump: String,
}

fn file_meta_pair(path: &Path) -> Option<(u64, i64)> {
    let meta = fs::metadata(path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let mtime_ns = meta
            .mtime()
            .saturating_mul(1_000_000_000)
            .saturating_add(meta.mtime_nsec());
        Some((meta.len(), mtime_ns))
    }
    #[cfg(not(unix))]
    {
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .and_then(|d| i64::try_from(d.as_nanos()).ok())
            .unwrap_or(0);
        Some((meta.len(), mtime_ns))
    }
}

fn store_write_fingerprint(paths: &SiltbedPaths) -> StoreWriteFingerprint {
    let main_meta = file_meta_pair(&paths.store_db());
    let wal_meta = file_meta_pair(&paths.store_db_wal());
    let dump_sql = "
        SELECT 'projects', id, name, kind, no_egress, allow_l1_sync, merged_into FROM projects ORDER BY id;
        SELECT 'aliases', kind, value, project_id FROM project_aliases ORDER BY kind, value;
        SELECT 'sources', id, provider, locator, fingerprint, cursor, parser_version, author_rule_version, file_len, file_mtime_ns, last_ok_at, last_error FROM sources ORDER BY id;
        SELECT 'sessions', id, provider, native_session_id, project_id, parent_session_id, title, cwd, vendor_meta, started_at, last_event_at, attribution_due, hex(attribution_stamp) FROM sessions ORDER BY id;
        SELECT 'events', id, provider, dedupe_key, role, author_kind, author_basis, origin_kind, text, quoted_spans, t3_quoted_spans, occurred_at FROM events ORDER BY id;
        SELECT 'se', session_id, event_id, ordinal, inherited, source_id, parser_version, author_rule_version, redactor_version FROM session_events ORDER BY session_id, event_id;
        SELECT 'memories', id, head_version_id, head_state, effective_version_id, effective_basis, pinned_at, archived_at FROM memories ORDER BY id;
        SELECT 'evidence', version_id, ord, event_id, source_state, denial_reasons FROM memory_evidence ORDER BY version_id, ord;
        SELECT 'changelog', seq, entity, entity_id, op FROM change_log ORDER BY seq;
    ";
    let full_dump = sqlite_query_ro(&paths.store_db(), dump_sql);
    StoreWriteFingerprint {
        main_meta,
        wal_meta,
        full_dump,
    }
}

fn codex_session_meta_line(uuid: &str, cwd: &str, originator: &str) -> String {
    json!({
        "timestamp": "2026-12-22T09:00:00.000Z",
        "type": "session_meta",
        "ordinal": 0,
        "payload": {
            "id": uuid,
            "cwd": cwd,
            "originator": originator,
            "thread_source": "user",
            "cli_version": "0.175.0"
        }
    })
    .to_string()
}

fn codex_user_line(
    ordinal: i64,
    id: &str,
    ts: &str,
    text: &str,
    client_id: Option<&str>,
) -> String {
    let mut env = json!({
        "timestamp": ts,
        "type": "event_msg",
        "ordinal": ordinal,
        "payload": {
            "type": "item_completed",
            "item": {
                "type": "UserMessage",
                "id": id,
                "content": [{"type": "text", "text": text}]
            }
        }
    });
    if let Some(cid) = client_id {
        env["metadata"] = json!({ "client_id": cid });
    }
    env.to_string()
}

async fn remember_verbatim_rule(
    writer: &WriterHandle,
    project_id: &ProjectId,
    provider: &str,
    session_id: &str,
    topic_key: &str,
    quote: &str,
    now_ms: i64,
) {
    let req = RememberRequest {
        actor: WriteActor::Agent,
        scope: Scope::Project,
        project_id: Some(project_id.clone()),
        origin_project_id: Some(project_id.clone()),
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
        provider: Some(provider.into()),
        native_session_id: Some(session_id.into()),
        git_branch: None,
        confidence: 0.9,
        valid_from: None,
        valid_to: None,
        expires_at: None,
        idempotency_key: None,
        allow_global_policy_override: false,
    };
    let outcome = writer
        .run(Priority::High, move |t| t.remember(&req, now_ms))
        .await
        .unwrap();
    assert!(
        matches!(outcome, RememberOutcome::Written { .. }),
        "unexpected remember outcome: {outcome:?}"
    );
}

fn bootstrap_bases(ro: &TruthStore, project_id: &ProjectId, now_ms: i64) -> Vec<EffectiveBasis> {
    ro.query_bootstrap_candidates(
        &BootstrapQuery {
            project_id: Some(project_id.clone()),
        },
        now_ms,
    )
    .unwrap()
    .into_iter()
    .filter_map(|e| e.effective_basis)
    .collect()
}

fn event_authors_by_key(paths: &SiltbedPaths, provider: &str) -> Vec<(String, String, String)> {
    let sql = format!(
        "SELECT dedupe_key, author_kind, author_basis FROM events WHERE provider = {} ORDER BY dedupe_key;",
        sql_quote(provider)
    );
    sqlite_query_ro(&paths.store_db(), &sql)
        .lines()
        .filter(|l| !l.is_empty())
        .map(|line| {
            let mut parts = line.split('|');
            (
                parts.next().unwrap().to_owned(),
                parts.next().unwrap().to_owned(),
                parts.next().unwrap().to_owned(),
            )
        })
        .collect()
}

/// 1. Three vendors (Claude, Codex, Antigravity) -> one round ingests all events, sessions,
/// and projects accurately (filtering out `/` and `home` cwd); a second round performs strictly
/// zero writes.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn three_vendors_ingest_correctly_and_second_round_is_zero_writes() {
    let tmp = TempDir::new().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("siltbed"));
    let claude_home = tmp.path().join("claude");
    let codex_home = tmp.path().join("codex");
    let gemini_home = tmp.path().join("gemini");
    let fake_home = PathBuf::from("/Users/siltbed-test-user");

    // Claude fixture (`cwd = /work/demo`) + an extra Claude session in user's home dir (must not become a project).
    let claude_uuid = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    let claude_home_uuid = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
    let claude_proj = claude_home.join("projects/-work-demo");
    fs::create_dir_all(&claude_proj).unwrap();
    fs::write(
        claude_proj.join(format!("{claude_uuid}.jsonl")),
        CLAUDE_FIXTURE,
    )
    .unwrap();
    let home_session_line = format!(
        "{}\n",
        json!({
            "type": "user",
            "uuid": "home-u1",
            "sessionId": claude_home_uuid,
            "timestamp": "2026-12-23T09:10:00.000Z",
            "cwd": fake_home.to_str().unwrap(),
            "origin": {"kind": "human"},
            "message": {"role": "user", "content": "Chat opened in home directory."}
        })
    );
    fs::write(
        claude_proj.join(format!("{claude_home_uuid}.jsonl")),
        home_session_line,
    )
    .unwrap();

    // Codex fixture (`cwd = /work/demo/alpha`, `git_remote = https://.../demo/alpha.git` -> Repo project).
    let codex_day = codex_home.join("sessions/2026/12/22");
    fs::create_dir_all(&codex_day).unwrap();
    fs::write(
        codex_day.join("rollout-2026-12-22T09-00-00-019488a0-0001-7000-8000-000000000001.jsonl"),
        CODEX_FIXTURE,
    )
    .unwrap();

    // Antigravity fixture (non-T3 under gemini_home).
    let agy_logs = gemini_home.join("antigravity/brain/agy-demo-1/.system_generated/logs");
    fs::create_dir_all(&agy_logs).unwrap();
    fs::write(agy_logs.join("transcript_full.jsonl"), ANTIGRAVITY_FIXTURE).unwrap();

    let truth = TruthStore::open_or_init(&paths).unwrap();
    let (writer_handle, writer_thread) = writer::spawn(truth).unwrap();
    let clock = TestClock::new(1_798_017_000_000);

    let (collector, collector_thread) = collect::spawn(
        CollectorConfig {
            paths: paths.clone(),
            home: Some(fake_home.clone()),
            homes: VendorHomes {
                claude: Some(claude_home),
                codex: Some(codex_home),
                gemini: Some(gemini_home),
                t3: None,
            },
            clock: clock.clock(),
        },
        writer_handle.clone(),
    )
    .unwrap();

    let r1 = collector.scan().await.unwrap();
    assert_eq!(r1.sources_scanned, 4);
    assert_eq!(r1.source_errors, Vec::new());

    let ro = TruthStore::open_read_only(&paths.store_db()).unwrap();
    let status = ro.store_status().unwrap();
    assert_eq!(status.sources, 4);
    assert_eq!(status.sessions, 4);
    assert!(status.events > 10, "expected events from all three vendors");

    // Verify projects: `/work/demo` (Dir from Claude) and `alpha` (Repo from Codex); home dir NOT created.
    let projects = ro.list_projects().unwrap();
    assert_eq!(projects.len(), 2);
    assert!(
        projects
            .iter()
            .any(|p| p.kind == ProjectKind::Dir
                && p.path_aliases.iter().any(|a| a.path == "/work/demo")),
        "missing Claude dir project: {projects:?}"
    );
    assert!(
        projects.iter().any(|p| p.kind == ProjectKind::Repo
            && p.path_aliases.iter().any(|a| a.path == "/work/demo/alpha")),
        "missing Codex repo project: {projects:?}"
    );
    assert!(
        !projects.iter().any(|p| p
            .path_aliases
            .iter()
            .any(|a| a.path == fake_home.to_str().unwrap())),
        "home directory must never become a project: {projects:?}"
    );

    // Every vendor's events are searchable via recall.
    let identity = ro.identity().unwrap();
    let (mut index, _) = IndexStore::open(&paths, &identity).unwrap();
    index.catch_up(&ro).unwrap();
    let RecallOutcome::Ok(all_events) = recall(
        &ro,
        &index,
        &RecallRequest {
            layer: RecallLayer::Transcripts,
            projects: RecallProjectFilter::All,
            limit: 50,
            ..RecallRequest::default()
        },
        clock.get(),
    )
    .unwrap() else {
        panic!("expected ok recall");
    };
    let providers: std::collections::BTreeSet<String> = all_events
        .hits
        .iter()
        .flat_map(|h| match &h.item {
            RecallHitItem::Event(ev) => ev
                .sessions
                .iter()
                .map(|s| s.provider.clone())
                .collect::<Vec<_>>(),
            RecallHitItem::Memory(_) => Vec::new(),
        })
        .collect();
    assert_eq!(
        providers,
        ["antigravity", "claude_code", "codex"]
            .into_iter()
            .map(str::to_owned)
            .collect()
    );

    // Second round: strictly zero writes to store.db and store.db-wal.
    let before = store_write_fingerprint(&paths);
    clock.advance_ms(5_000);
    let r2 = collector.scan().await.unwrap();
    assert_eq!(r2.batches_ingested, 0);
    assert_eq!(r2.attributions_updated, 0);
    assert_eq!(r2.verifications_run, 0);
    assert_eq!(store_write_fingerprint(&paths), before);

    collector_thread.shut_down();
    writer_thread.shut_down();
}

/// 2. Replacing a Codex log with equal-length content differing only in `client_id`
/// (human record -> agent record) revokes the previously auto-promoted `human_verbatim` memory.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn codex_equal_length_client_id_swap_revokes_verbatim_promotion() {
    let tmp = TempDir::new().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("siltbed"));
    let codex_home = tmp.path().join("codex");
    let t3_home = tmp.path().join("t3");

    let uuid = "019488a0-0001-7000-8000-000000000010";
    let day_dir = codex_home.join("sessions/2026/12/22");
    fs::create_dir_all(&day_dir).unwrap();
    let rollout_path = day_dir.join(format!("rollout-2026-12-22T09-00-00-{uuid}.jsonl"));

    let make_log = |client_id: &str| {
        format!(
            "{}\n{}\n",
            codex_session_meta_line(uuid, "/work/swap-demo", "T3 Code"),
            codex_user_line(
                1,
                "usr-1",
                "2026-12-22T09:00:05.000Z",
                PHRASE,
                Some(client_id)
            )
        )
    };
    let log_human = make_log("msg-001");
    let log_agent = make_log("msg-002");
    assert_eq!(
        log_human.len(),
        log_agent.len(),
        "test requires exact equal byte length"
    );
    fs::write(&rollout_path, &log_human).unwrap();

    let t3_db = init_t3_db(&t3_home);
    insert_t3_project(&t3_db, "p1", "/work/swap-demo");
    insert_t3_thread(&t3_db, "th-1", "p1", "Swap test", "pt-1", "{}");
    insert_t3_provider_thread(&t3_db, "pt-1", "th-1", "codex", uuid);
    insert_t3_message(
        &t3_db,
        "msg-001",
        "th-1",
        "2026-12-22T09:00:05.000Z",
        "user",
        "web",
        PHRASE,
    );
    insert_t3_message(
        &t3_db,
        "msg-002",
        "th-1",
        "2026-12-22T09:00:06.000Z",
        "agent",
        "agent",
        PHRASE,
    );

    let truth = TruthStore::open_or_init(&paths).unwrap();
    let (writer_handle, writer_thread) = writer::spawn(truth).unwrap();
    let now_ms = 1_797_930_100_000_i64; // 2026-12-22T09:01:40Z
    let clock = TestClock::new(now_ms);

    let (collector, collector_thread) = collect::spawn(
        CollectorConfig {
            paths: paths.clone(),
            home: None,
            homes: VendorHomes {
                codex: Some(codex_home),
                t3: Some(t3_home),
                ..VendorHomes::default()
            },
            clock: clock.clock(),
        },
        writer_handle.clone(),
    )
    .unwrap();

    let _ = collector.scan().await.unwrap();
    assert_eq!(
        event_authors_by_key(&paths, "codex"),
        vec![(
            format!("{uuid}:usr-1"),
            "human".into(),
            "t3_user_web".into()
        )]
    );

    let ro = TruthStore::open_read_only(&paths.store_db()).unwrap();
    let project_id = ro.list_projects().unwrap()[0].project_id.clone();
    remember_verbatim_rule(
        &writer_handle,
        &project_id,
        "codex",
        uuid,
        "swap-rule",
        PHRASE,
        clock.get(),
    )
    .await;
    let _ = collector.scan().await.unwrap();
    assert_eq!(
        bootstrap_bases(&ro, &project_id, clock.get()),
        vec![EffectiveBasis::HumanVerbatim]
    );

    // Replace file with equal-length content whose only difference is `client_id`.
    std::thread::sleep(Duration::from_millis(5));
    fs::write(&rollout_path, &log_agent).unwrap();
    clock.advance_ms(1_000);
    let _ = collector.scan().await.unwrap();

    assert_eq!(
        event_authors_by_key(&paths, "codex"),
        vec![(format!("{uuid}:usr-1"), "agent".into(), "t3_agent".into())]
    );
    assert_eq!(bootstrap_bases(&ro, &project_id, clock.get()), Vec::new());

    collector_thread.shut_down();
    writer_thread.shut_down();
}

/// 3. Appending a line reads only the new content; truncating and emptying reread from start
/// and re-attribute authors cleanly.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn append_incremental_then_truncate_and_empty_reread_and_reattribute() {
    let tmp = TempDir::new().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("siltbed"));
    let codex_home = tmp.path().join("codex");
    let t3_home = tmp.path().join("t3");

    let uuid = "019488a0-0001-7000-8000-000000000020";
    let day_dir = codex_home.join("sessions/2026/12/22");
    fs::create_dir_all(&day_dir).unwrap();
    let rollout_path = day_dir.join(format!("rollout-2026-12-22T09-00-00-{uuid}.jsonl"));

    let head = codex_session_meta_line(uuid, "/work/append-demo", "T3 Code");
    let line1 = codex_user_line(
        1,
        "usr-1",
        "2026-12-22T09:00:05.000Z",
        "Always format code before pushing.",
        Some("m1"),
    );
    let line2 = codex_user_line(
        2,
        "usr-2",
        "2026-12-22T09:00:15.000Z",
        "Never commit build artifacts.",
        Some("m2"),
    );
    let initial = format!("{head}\n{line1}\n");
    fs::write(&rollout_path, &initial).unwrap();

    let t3_db = init_t3_db(&t3_home);
    insert_t3_project(&t3_db, "p1", "/work/append-demo");
    insert_t3_thread(&t3_db, "th-1", "p1", "Append test", "pt-1", "{}");
    insert_t3_provider_thread(&t3_db, "pt-1", "th-1", "codex", uuid);
    insert_t3_message(
        &t3_db,
        "m1",
        "th-1",
        "2026-12-22T09:00:05.000Z",
        "user",
        "web",
        "Always format code before pushing.",
    );
    insert_t3_message(
        &t3_db,
        "m2",
        "th-1",
        "2026-12-22T09:00:15.000Z",
        "user",
        "web",
        "Never commit build artifacts.",
    );

    let truth = TruthStore::open_or_init(&paths).unwrap();
    let (writer_handle, writer_thread) = writer::spawn(truth).unwrap();
    let clock = TestClock::new(1_797_930_100_000);

    let (collector, collector_thread) = collect::spawn(
        CollectorConfig {
            paths: paths.clone(),
            home: None,
            homes: VendorHomes {
                codex: Some(codex_home),
                t3: Some(t3_home),
                ..VendorHomes::default()
            },
            clock: clock.clock(),
        },
        writer_handle.clone(),
    )
    .unwrap();

    let _ = collector.scan().await.unwrap();
    let ro = TruthStore::open_read_only(&paths.store_db()).unwrap();
    let st1 = ro
        .source_state("codex", &format!("rollout:{uuid}"))
        .unwrap()
        .unwrap();
    assert_eq!(st1.cursor.byte_offset, initial.len() as u64);
    assert_eq!(
        event_authors_by_key(&paths, "codex"),
        vec![(
            format!("{uuid}:usr-1"),
            "human".into(),
            "t3_user_web".into()
        )]
    );

    // Append line 2: cursor advances incrementally and both messages are human.
    std::thread::sleep(Duration::from_millis(5));
    {
        let mut f = OpenOptions::new().append(true).open(&rollout_path).unwrap();
        writeln!(f, "{line2}").unwrap();
    }
    clock.advance_ms(1_000);
    let _ = collector.scan().await.unwrap();
    let st2 = ro
        .source_state("codex", &format!("rollout:{uuid}"))
        .unwrap()
        .unwrap();
    let expected_len2 = initial.len() + line2.len() + 1;
    assert_eq!(st2.cursor.byte_offset, expected_len2 as u64);
    assert_eq!(
        event_authors_by_key(&paths, "codex"),
        vec![
            (
                format!("{uuid}:usr-1"),
                "human".into(),
                "t3_user_web".into()
            ),
            (
                format!("{uuid}:usr-2"),
                "human".into(),
                "t3_user_web".into()
            ),
        ]
    );

    // Truncate back to line 1 only: rereads from start and revokes usr-2 to `t3_unmatched`.
    std::thread::sleep(Duration::from_millis(5));
    fs::write(&rollout_path, &initial).unwrap();
    clock.advance_ms(1_000);
    let _ = collector.scan().await.unwrap();
    let st3 = ro
        .source_state("codex", &format!("rollout:{uuid}"))
        .unwrap()
        .unwrap();
    assert_eq!(st3.cursor.byte_offset, initial.len() as u64);
    assert_eq!(
        event_authors_by_key(&paths, "codex"),
        vec![
            (
                format!("{uuid}:usr-1"),
                "human".into(),
                "t3_user_web".into()
            ),
            (
                format!("{uuid}:usr-2"),
                "unknown".into(),
                "t3_unmatched".into()
            ),
        ]
    );

    // Empty the file completely (0 bytes): `ParseBatch.session` is None, yet `native_session_id`
    // is still submitted with `reread = true`, revoking usr-1 as well.
    std::thread::sleep(Duration::from_millis(5));
    fs::write(&rollout_path, "").unwrap();
    clock.advance_ms(1_000);
    let _ = collector.scan().await.unwrap();
    let st4 = ro
        .source_state("codex", &format!("rollout:{uuid}"))
        .unwrap()
        .unwrap();
    assert_eq!(st4.cursor, SourceCursor::default());
    assert_eq!(st4.file.map(|f| f.len), Some(0));
    assert_eq!(
        event_authors_by_key(&paths, "codex"),
        vec![
            (
                format!("{uuid}:usr-1"),
                "unknown".into(),
                "t3_unmatched".into()
            ),
            (
                format!("{uuid}:usr-2"),
                "unknown".into(),
                "t3_unmatched".into()
            ),
        ]
    );

    collector_thread.shut_down();
    writer_thread.shut_down();
}

/// 4. T3 record arrives late, is edited in place (same row count), thread moves to another
/// session, unplaced thread changes, and re-running attribution twice does strictly zero writes.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn t3_late_arrival_edit_move_unplaced_and_zero_write_idempotency() {
    let tmp = TempDir::new().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("siltbed"));
    let codex_home = tmp.path().join("codex");
    let t3_home = tmp.path().join("t3");

    let uuid = "019488a0-0001-7000-8000-000000000030";
    let other_uuid = "019488a0-0001-7000-8000-000000000031";
    let day_dir = codex_home.join("sessions/2026/12/22");
    fs::create_dir_all(&day_dir).unwrap();
    let rollout_path = day_dir.join(format!("rollout-2026-12-22T09-00-00-{uuid}.jsonl"));
    // No client_id here so unplaced-thread ambiguity also exercises text matching!
    fs::write(
        &rollout_path,
        format!(
            "{}\n{}\n",
            codex_session_meta_line(uuid, "/work/t3-lifecycle", "T3 Code"),
            codex_user_line(1, "usr-1", "2026-12-22T09:00:05.000Z", PHRASE, None)
        ),
    )
    .unwrap();

    // Empty T3 DB initially (no thread or message for `uuid` yet).
    let t3_db = init_t3_db(&t3_home);

    let truth = TruthStore::open_or_init(&paths).unwrap();
    let (writer_handle, writer_thread) = writer::spawn(truth).unwrap();
    let clock = TestClock::new(1_797_930_100_000);

    let (collector, collector_thread) = collect::spawn(
        CollectorConfig {
            paths: paths.clone(),
            home: None,
            homes: VendorHomes {
                codex: Some(codex_home),
                t3: Some(t3_home),
                ..VendorHomes::default()
            },
            clock: clock.clock(),
        },
        writer_handle.clone(),
    )
    .unwrap();

    // Round 1: no T3 record yet -> unmatched, memory stays proposed.
    let _ = collector.scan().await.unwrap();
    assert_eq!(
        event_authors_by_key(&paths, "codex"),
        vec![(
            format!("{uuid}:usr-1"),
            "unknown".into(),
            "t3_unmatched".into()
        )]
    );
    let ro = TruthStore::open_read_only(&paths.store_db()).unwrap();
    let project_id = ro.list_projects().unwrap()[0].project_id.clone();
    remember_verbatim_rule(
        &writer_handle,
        &project_id,
        "codex",
        uuid,
        "t3-late-rule",
        PHRASE,
        clock.get(),
    )
    .await;
    let _ = collector.scan().await.unwrap();
    assert_eq!(bootstrap_bases(&ro, &project_id, clock.get()), Vec::new());

    // Round 2: T3 record arrives late -> becomes human and promotes memory.
    std::thread::sleep(Duration::from_millis(5));
    insert_t3_project(&t3_db, "p1", "/work/t3-lifecycle");
    insert_t3_thread(&t3_db, "th-1", "p1", "Late thread", "pt-1", "{}");
    insert_t3_provider_thread(&t3_db, "pt-1", "th-1", "codex", uuid);
    insert_t3_message(
        &t3_db,
        "m-late",
        "th-1",
        "2026-12-22T09:00:06.000Z",
        "user",
        "web",
        PHRASE,
    );
    clock.advance_ms(1_000);
    let _ = collector.scan().await.unwrap();
    assert_eq!(
        event_authors_by_key(&paths, "codex"),
        vec![(
            format!("{uuid}:usr-1"),
            "human".into(),
            "t3_user_web".into()
        )]
    );
    assert_eq!(
        bootstrap_bases(&ro, &project_id, clock.get()),
        vec![EffectiveBasis::HumanVerbatim]
    );

    // Re-run twice with nothing changed -> strictly zero writes.
    let snap_human = store_write_fingerprint(&paths);
    let _ = collector.scan().await.unwrap();
    let _ = collector.scan().await.unwrap();
    assert_eq!(store_write_fingerprint(&paths), snap_human);

    // Round 3: T3 record author edited in-place (`user/web` -> `agent/agent`, same row count).
    std::thread::sleep(Duration::from_millis(5));
    insert_t3_message(
        &t3_db,
        "m-late",
        "th-1",
        "2026-12-22T09:00:06.000Z",
        "agent",
        "agent",
        PHRASE,
    );
    clock.advance_ms(1_000);
    let _ = collector.scan().await.unwrap();
    assert_eq!(
        event_authors_by_key(&paths, "codex"),
        vec![(format!("{uuid}:usr-1"), "agent".into(), "t3_agent".into())]
    );
    assert_eq!(bootstrap_bases(&ro, &project_id, clock.get()), Vec::new());

    // Restore `user/web` -> re-promoted, then add an unplaced thread with a nearby message -> ambiguous!
    std::thread::sleep(Duration::from_millis(5));
    insert_t3_message(
        &t3_db,
        "m-late",
        "th-1",
        "2026-12-22T09:00:06.000Z",
        "user",
        "web",
        PHRASE,
    );
    clock.advance_ms(1_000);
    let _ = collector.scan().await.unwrap();
    assert_eq!(
        bootstrap_bases(&ro, &project_id, clock.get()),
        vec![EffectiveBasis::HumanVerbatim]
    );

    // Add a broken provider_thread mapping -> `th-unplaced` enters `unplaced_thread_ids` with a
    // nearby message -> all T3-managed sessions recompute and revoke human.
    std::thread::sleep(Duration::from_millis(5));
    insert_t3_thread(&t3_db, "th-unplaced", "p1", "Broken", "pt-bad", "{}");
    sqlite_exec(
        &t3_db,
        "INSERT INTO orchestration_v2_projection_provider_threads(
            provider_thread_id, thread_id, driver, status, updated_at, payload_json
         ) VALUES ('pt-bad', 'th-unplaced', 'codex', 'active', '2026-12-22T09:00:00.000Z', 'not-json');",
    );
    insert_t3_message(
        &t3_db,
        "m-unplaced",
        "th-unplaced",
        "2026-12-22T09:00:07.000Z",
        "agent",
        "agent",
        "anything",
    );
    clock.advance_ms(1_000);
    let _ = collector.scan().await.unwrap();
    assert_eq!(
        event_authors_by_key(&paths, "codex"),
        vec![(
            format!("{uuid}:usr-1"),
            "unknown".into(),
            "t3_ambiguous".into()
        )]
    );
    assert_eq!(bootstrap_bases(&ro, &project_id, clock.get()), Vec::new());

    // Remove unplaced thread -> back to human; then move `th-1` to `other_uuid` -> revoked to `t3_unmatched`!
    std::thread::sleep(Duration::from_millis(5));
    sqlite_exec(
        &t3_db,
        "DELETE FROM orchestration_v2_projection_provider_threads WHERE provider_thread_id = 'pt-bad';",
    );
    clock.advance_ms(1_000);
    let _ = collector.scan().await.unwrap();
    assert_eq!(
        bootstrap_bases(&ro, &project_id, clock.get()),
        vec![EffectiveBasis::HumanVerbatim]
    );

    std::thread::sleep(Duration::from_millis(5));
    insert_t3_provider_thread(&t3_db, "pt-1", "th-1", "codex", other_uuid);
    clock.advance_ms(1_000);
    let _ = collector.scan().await.unwrap();
    assert_eq!(
        event_authors_by_key(&paths, "codex"),
        vec![(
            format!("{uuid}:usr-1"),
            "unknown".into(),
            "t3_unmatched".into()
        )]
    );
    assert_eq!(bootstrap_bases(&ro, &project_id, clock.get()), Vec::new());

    // Two final scans do strictly zero writes.
    let snap_final = store_write_fingerprint(&paths);
    let _ = collector.scan().await.unwrap();
    let _ = collector.scan().await.unwrap();
    assert_eq!(store_write_fingerprint(&paths), snap_final);

    collector_thread.shut_down();
    writer_thread.shut_down();
}

/// 5. Stopping after ingest but before attribution still completes attribution after restart.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn crash_between_ingest_and_attribution_still_attributes_on_restart() {
    let tmp = TempDir::new().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("siltbed"));
    let codex_home = tmp.path().join("codex");
    let t3_home = tmp.path().join("t3");

    let uuid = "019488a0-0001-7000-8000-000000000040";
    let day_dir = codex_home.join("sessions/2026/12/22");
    fs::create_dir_all(&day_dir).unwrap();
    let rollout_path = day_dir.join(format!("rollout-2026-12-22T09-00-00-{uuid}.jsonl"));
    let content = format!(
        "{}\n{}\n",
        codex_session_meta_line(uuid, "/work/crash-demo", "T3 Code"),
        codex_user_line(
            1,
            "usr-1",
            "2026-12-22T09:00:05.000Z",
            PHRASE,
            Some("m-crash")
        )
    );
    fs::write(&rollout_path, &content).unwrap();

    let t3_db = init_t3_db(&t3_home);
    insert_t3_project(&t3_db, "p1", "/work/crash-demo");
    insert_t3_thread(&t3_db, "th-crash", "p1", "Crash test", "pt-crash", "{}");
    insert_t3_provider_thread(&t3_db, "pt-crash", "th-crash", "codex", uuid);
    insert_t3_message(
        &t3_db,
        "m-crash",
        "th-crash",
        "2026-12-22T09:00:05.000Z",
        "user",
        "web",
        PHRASE,
    );

    // Simulate a daemon that ingested the Codex file to EOF (recording `file_len` and
    // `file_mtime_ns` and setting `attribution_due = 1`), then crashed before running attribution.
    let now_ms = 1_797_930_100_000_i64;
    {
        let mut truth = TruthStore::open_or_init(&paths).unwrap();
        let EnsureProjectOutcome::Resolved(proj) = truth
            .ensure_project(
                &ProjectIdentity {
                    cwd: Some("/work/crash-demo".into()),
                    ..ProjectIdentity::default()
                },
                now_ms,
            )
            .unwrap()
        else {
            panic!("project");
        };
        let (len, mtime_ns) = file_meta_pair(&rollout_path).unwrap();
        let batch = IngestBatch {
            provider: "codex".into(),
            locator: format!("rollout:{uuid}"),
            expected_cursor: None,
            next_cursor: SourceCursor {
                byte_offset: len,
                item: 0,
            },
            fingerprint: None,
            parser_version: 1,
            author_rule_version: 1,
            file: Some(SourceFile { len, mtime_ns }),
            reread: false,
            sessions: vec![SessionInput {
                native_session_id: uuid.into(),
                project_id: Some(proj.project_id),
                parent_native_session_id: None,
                parent_from_t3: false,
                title: None,
                cwd: Some("/work/crash-demo".into()),
                vendor_meta: None,
                started_at: Some(1_797_930_005_000),
                last_event_at: Some(1_797_930_005_000),
            }],
            events: vec![NormalizedEvent {
                provider: "codex".into(),
                native_session_id: uuid.into(),
                dedupe_key: format!("{uuid}:usr-1"),
                native_event_id: Some("usr-1".into()),
                ordinal: 1,
                role: TranscriptRole::User,
                author_kind: AuthorKind::Unknown,
                author_basis: "t3_unattributed".into(),
                author_rule_version: 1,
                origin_kind: OriginKind::Unknown,
                text: PHRASE.into(),
                quoted_spans: Vec::new(),
                t3_quoted_spans: Vec::new(),
                actions: Vec::new(),
                vendor_meta: json!({"originator": "T3 Code", "thread_source": "user", "client_id": "m-crash"}),
                parser_version: 1,
                occurred_at: Some(1_797_930_005_000),
            }],
            issues: Vec::new(),
        };
        assert!(matches!(
            truth.ingest_batch(&batch, now_ms).unwrap(),
            IngestOutcome::Applied(_)
        ));
        let cands = truth.attribution_candidates().unwrap();
        assert_eq!(cands.len(), 1);
        assert!(cands[0].due);
        assert_eq!(cands[0].stamp, None);
    }

    // Restart collector: even though the file has NOT changed since before the crash,
    // `attribution_due = 1` triggers attribution and promotes the prompt to `human / t3_user_web`.
    let truth = TruthStore::open_or_init(&paths).unwrap();
    let (writer_handle, writer_thread) = writer::spawn(truth).unwrap();
    let clock = TestClock::new(now_ms + 10_000);
    let (collector, collector_thread) = collect::spawn(
        CollectorConfig {
            paths: paths.clone(),
            home: None,
            homes: VendorHomes {
                codex: Some(codex_home),
                t3: Some(t3_home),
                ..VendorHomes::default()
            },
            clock: clock.clock(),
        },
        writer_handle.clone(),
    )
    .unwrap();

    let _ = collector.scan().await.unwrap();
    assert_eq!(
        event_authors_by_key(&paths, "codex"),
        vec![(
            format!("{uuid}:usr-1"),
            "human".into(),
            "t3_user_web".into()
        )]
    );
    let ro = TruthStore::open_read_only(&paths.store_db()).unwrap();
    let cands = ro.attribution_candidates().unwrap();
    assert_eq!(cands.len(), 1);
    assert!(!cands[0].due);
    assert!(cands[0].stamp.is_some());

    collector_thread.shut_down();
    writer_thread.shut_down();
}

/// 6. Upgrading `parser_version` rereads immediately while preserving known T3 authors even when
/// T3 is unreadable; upgrading `author_rule_version` on a T3-hosted session is deferred while T3
/// is unreadable so known authors remain intact, then completes once T3 is readable again.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn version_upgrade_rescans_and_preserves_known_authors_when_t3_unreadable() {
    let tmp = TempDir::new().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("siltbed"));
    let codex_home = tmp.path().join("codex");
    let t3_home = tmp.path().join("t3");

    let uuid_parser = "019488a0-0001-7000-8000-000000000050";
    let uuid_author = "019488a0-0001-7000-8000-000000000051";
    let day_dir = codex_home.join("sessions/2026/12/22");
    fs::create_dir_all(&day_dir).unwrap();

    for (uuid, cid) in [(uuid_parser, "m-p"), (uuid_author, "m-a")] {
        let path = day_dir.join(format!("rollout-2026-12-22T09-00-00-{uuid}.jsonl"));
        fs::write(
            &path,
            format!(
                "{}\n{}\n",
                codex_session_meta_line(uuid, "/work/ver-demo", "T3 Code"),
                codex_user_line(1, "usr-1", "2026-12-22T09:00:05.000Z", PHRASE, Some(cid))
            ),
        )
        .unwrap();
    }

    let t3_db = init_t3_db(&t3_home);
    insert_t3_project(&t3_db, "p1", "/work/ver-demo");
    insert_t3_thread(&t3_db, "th-p", "p1", "Parser ver", "pt-p", "{}");
    insert_t3_provider_thread(&t3_db, "pt-p", "th-p", "codex", uuid_parser);
    insert_t3_message(
        &t3_db,
        "m-p",
        "th-p",
        "2026-12-22T09:00:05.000Z",
        "user",
        "web",
        PHRASE,
    );
    insert_t3_thread(&t3_db, "th-a", "p1", "Author ver", "pt-a", "{}");
    insert_t3_provider_thread(&t3_db, "pt-a", "th-a", "codex", uuid_author);
    insert_t3_message(
        &t3_db,
        "m-a",
        "th-a",
        "2026-12-22T09:00:05.000Z",
        "user",
        "web",
        PHRASE,
    );

    let now_ms = 1_797_930_100_000_i64;
    let clock = TestClock::new(now_ms);
    {
        let truth = TruthStore::open_or_init(&paths).unwrap();
        let (writer_handle, writer_thread) = writer::spawn(truth).unwrap();
        let (collector, collector_thread) = collect::spawn(
            CollectorConfig {
                paths: paths.clone(),
                home: None,
                homes: VendorHomes {
                    codex: Some(codex_home.clone()),
                    t3: Some(t3_home.clone()),
                    ..VendorHomes::default()
                },
                clock: clock.clock(),
            },
            writer_handle,
        )
        .unwrap();
        let _ = collector.scan().await.unwrap();
        assert_eq!(
            event_authors_by_key(&paths, "codex"),
            vec![
                (
                    format!("{uuid_parser}:usr-1"),
                    "human".into(),
                    "t3_user_web".into()
                ),
                (
                    format!("{uuid_author}:usr-1"),
                    "human".into(),
                    "t3_user_web".into()
                ),
            ]
        );
        collector_thread.shut_down();
        writer_thread.shut_down();
    }

    // Simulate older stored versions in `sources` + `session_events`:
    // - `uuid_parser` is behind on `parser_version` (0 < 1)
    // - `uuid_author` is behind on `author_rule_version` (0 < 1)
    sqlite_exec(
        &paths.store_db(),
        &format!(
            "UPDATE sources SET parser_version = 0 WHERE locator = 'rollout:{uuid_parser}';
             UPDATE session_events SET parser_version = 0 WHERE session_id = {};
             UPDATE sources SET author_rule_version = 0 WHERE locator = 'rollout:{uuid_author}';
             UPDATE session_events SET author_rule_version = 0 WHERE session_id = {};",
            sql_quote(derive_session_id("codex", uuid_parser).as_str()),
            sql_quote(derive_session_id("codex", uuid_author).as_str()),
        ),
    );

    // Lock T3 DB exclusively so T3 is unreadable (`T3Unavailable::Busy`).
    let lock = SqliteExclusiveLock::acquire(&t3_db);

    let truth = TruthStore::open_or_init(&paths).unwrap();
    let (writer_handle, writer_thread) = writer::spawn(truth).unwrap();
    let (collector, collector_thread) = collect::spawn(
        CollectorConfig {
            paths: paths.clone(),
            home: None,
            homes: VendorHomes {
                codex: Some(codex_home),
                t3: Some(t3_home),
                ..VendorHomes::default()
            },
            clock: clock.clock(),
        },
        writer_handle,
    )
    .unwrap();

    let _ = collector.scan().await.unwrap();
    let ro = TruthStore::open_read_only(&paths.store_db()).unwrap();

    // `parser_version` upgraded immediately (0 -> 2) without losing `human / t3_user_web`.
    let st_p = ro
        .source_state("codex", &format!("rollout:{uuid_parser}"))
        .unwrap()
        .unwrap();
    assert_eq!(st_p.parser_version, 2);

    // `author_rule_version` stayed deferred (still 0) because T3 was locked.
    let st_a = ro
        .source_state("codex", &format!("rollout:{uuid_author}"))
        .unwrap()
        .unwrap();
    assert_eq!(st_a.author_rule_version, 0);

    // Both sessions kept their known `human / t3_user_web` authors!
    assert_eq!(
        event_authors_by_key(&paths, "codex"),
        vec![
            (
                format!("{uuid_parser}:usr-1"),
                "human".into(),
                "t3_user_web".into()
            ),
            (
                format!("{uuid_author}:usr-1"),
                "human".into(),
                "t3_user_web".into()
            ),
        ]
    );

    // Release T3 lock: next scan performs the deferred `author_rule_version` reread (0 -> 1)
    // and re-attributes cleanly.
    drop(lock);
    clock.advance_ms(5_000);
    let _ = collector.scan().await.unwrap();
    let st_a2 = ro
        .source_state("codex", &format!("rollout:{uuid_author}"))
        .unwrap()
        .unwrap();
    assert_eq!(st_a2.author_rule_version, 1);
    assert_eq!(
        event_authors_by_key(&paths, "codex"),
        vec![
            (
                format!("{uuid_parser}:usr-1"),
                "human".into(),
                "t3_user_web".into()
            ),
            (
                format!("{uuid_author}:usr-1"),
                "human".into(),
                "t3_user_web".into()
            ),
        ]
    );

    collector_thread.shut_down();
    writer_thread.shut_down();
}

/// 7. One failing source does not block other sources, backs off by 1, 2, 4... minutes, and
/// clears its error once readable again.
#[cfg(unix)]
#[tokio::test]
async fn failing_source_does_not_block_others_and_follows_exponential_backoff() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("siltbed"));
    let claude_home = tmp.path().join("claude");
    let proj_dir = claude_home.join("projects/-work-backoff");
    fs::create_dir_all(&proj_dir).unwrap();

    let good_uuid = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";
    let bad_uuid = "dddddddd-dddd-4ddd-8ddd-dddddddddddd";
    let make_claude = |uuid: &str, text: &str| {
        format!(
            "{}\n",
            json!({
                "type": "user",
                "uuid": format!("u-{uuid}"),
                "sessionId": uuid,
                "timestamp": "2026-12-23T09:00:00.000Z",
                "cwd": "/work/backoff",
                "origin": {"kind": "human"},
                "message": {"role": "user", "content": text}
            })
        )
    };
    fs::write(
        proj_dir.join(format!("{good_uuid}.jsonl")),
        make_claude(good_uuid, "Good source message."),
    )
    .unwrap();
    let bad_path = proj_dir.join(format!("{bad_uuid}.jsonl"));
    fs::write(&bad_path, make_claude(bad_uuid, "Initially unreadable.")).unwrap();
    fs::set_permissions(&bad_path, fs::Permissions::from_mode(0o000)).unwrap();

    let t0 = 1_798_017_000_000_i64;
    let clock = TestClock::new(t0);
    let truth = TruthStore::open_or_init(&paths).unwrap();
    let (writer_handle, writer_thread) = writer::spawn(truth).unwrap();

    let (collector, collector_thread) = collect::spawn(
        CollectorConfig {
            paths: paths.clone(),
            home: None,
            homes: VendorHomes {
                claude: Some(claude_home),
                ..VendorHomes::default()
            },
            clock: clock.clock(),
        },
        writer_handle,
    )
    .unwrap();

    // Round 1 (note: startup round may already have failed once at t0, so check error state).
    let r1 = collector.scan().await.unwrap();
    let ro = TruthStore::open_read_only(&paths.store_db()).unwrap();
    assert_eq!(ro.store_status().unwrap().events, 1, "good source ingested");
    assert_eq!(r1.source_errors.len(), 1);
    assert_eq!(r1.source_errors[0].provider, "claude_code");
    assert_eq!(r1.source_errors[0].error_code, "permission_denied");
    assert_eq!(r1.source_errors[0].backoff_until_ms, Some(t0 + 60_000));

    // +30 s: still in backoff -> bad source is skipped, backoff unchanged.
    clock.advance_ms(30_000);
    let r2 = collector.scan().await.unwrap();
    assert_eq!(r2.sources_scanned, 1, "backed-off source must be skipped");
    assert_eq!(r2.source_errors[0].backoff_until_ms, Some(t0 + 60_000));

    // +60 s: retried and fails a second time -> backoff becomes 2 min from now.
    let t1 = clock.advance_ms(30_000);
    assert_eq!(t1, t0 + 60_000);
    let r3 = collector.scan().await.unwrap();
    assert_eq!(r3.sources_scanned, 2);
    assert_eq!(r3.source_errors[0].backoff_until_ms, Some(t1 + 120_000));

    // +120 s: fails a third time -> backoff becomes 4 min from now.
    let t2 = clock.advance_ms(120_000);
    let r4 = collector.scan().await.unwrap();
    assert_eq!(r4.source_errors[0].backoff_until_ms, Some(t2 + 240_000));

    // Restore permissions & advance past backoff -> ingested and error cleared!
    fs::set_permissions(&bad_path, fs::Permissions::from_mode(0o600)).unwrap();
    clock.advance_ms(240_000);
    let r5 = collector.scan().await.unwrap();
    assert_eq!(r5.source_errors, Vec::new());
    assert_eq!(collector.source_errors(), Vec::new());
    assert_eq!(ro.store_status().unwrap().events, 2);

    collector_thread.shut_down();
    writer_thread.shut_down();
}

/// 8. Appending a line to a watched transcript is automatically ingested within 5 seconds
/// without calling `scan()`.
#[tokio::test]
async fn watcher_ingests_appended_line_within_five_seconds() {
    let tmp = TempDir::new().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("siltbed"));
    let claude_home = tmp.path().join("claude");
    let proj_dir = claude_home.join("projects/-work-watch");
    fs::create_dir_all(&proj_dir).unwrap();

    let uuid = "eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee";
    let log_path = proj_dir.join(format!("{uuid}.jsonl"));
    let line1 = json!({
        "type": "user",
        "uuid": "watch-u1",
        "sessionId": uuid,
        "timestamp": "2026-12-23T09:00:00.000Z",
        "cwd": "/work/watch",
        "origin": {"kind": "human"},
        "message": {"role": "user", "content": "Initial watched line."}
    });
    fs::write(&log_path, format!("{line1}\n")).unwrap();

    let truth = TruthStore::open_or_init(&paths).unwrap();
    let (writer_handle, writer_thread) = writer::spawn(truth).unwrap();
    let clock = TestClock::new(1_798_017_000_000);

    let (collector, collector_thread) = collect::spawn(
        CollectorConfig {
            paths: paths.clone(),
            home: None,
            homes: VendorHomes {
                claude: Some(claude_home),
                ..VendorHomes::default()
            },
            clock: clock.clock(),
        },
        writer_handle,
    )
    .unwrap();

    // Wait for initial scan to complete.
    let _ = collector.scan().await.unwrap();
    let ro = TruthStore::open_read_only(&paths.store_db()).unwrap();
    assert_eq!(ro.store_status().unwrap().events, 1);

    // Append a second line WITHOUT calling `scan()` and wait up to 5 seconds.
    let line2 = json!({
        "type": "user",
        "uuid": "watch-u2",
        "sessionId": uuid,
        "timestamp": "2026-12-23T09:00:05.000Z",
        "cwd": "/work/watch",
        "origin": {"kind": "human"},
        "message": {"role": "user", "content": "Appended watched line."}
    });
    {
        let mut f = OpenOptions::new().append(true).open(&log_path).unwrap();
        writeln!(f, "{line2}").unwrap();
        f.sync_all().unwrap();
    }

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut ingested = false;
    while Instant::now() < deadline {
        if ro.store_status().unwrap().events == 2 {
            ingested = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(ingested, "appended line was not ingested within 5 seconds");

    collector_thread.shut_down();
    writer_thread.shut_down();
}

/// 9. Halted writer stops collection cleanly (`CollectError::Stopped`), and shutting down the
/// writer before the collector is treated as a normal stop.
#[tokio::test]
async fn halted_or_shut_down_writer_stops_collector_cleanly() {
    let tmp = TempDir::new().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("siltbed"));
    let truth = TruthStore::open_or_init(&paths).unwrap();
    let (writer_handle, writer_thread) = writer::spawn(truth).unwrap();
    let clock = TestClock::new(1_798_017_000_000);

    let (collector, collector_thread) = collect::spawn(
        CollectorConfig {
            paths: paths.clone(),
            home: None,
            homes: VendorHomes::default(),
            clock: clock.clock(),
        },
        writer_handle.clone(),
    )
    .unwrap();
    let _ = collector.scan().await.unwrap();

    // Halting the writer stops further collection cleanly.
    writer_handle.halt("simulated_corruption");
    assert!(matches!(collector.scan().await, Err(CollectError::Stopped)));
    collector_thread.shut_down();
    writer_thread.shut_down();

    // Shutting down the writer BEFORE the collector is also treated as a clean stop.
    let tmp2 = TempDir::new().unwrap();
    let paths2 = SiltbedPaths::from_root(tmp2.path().join("siltbed"));
    let truth2 = TruthStore::open_or_init(&paths2).unwrap();
    let (writer_handle2, writer_thread2) = writer::spawn(truth2).unwrap();
    let (collector2, collector_thread2) = collect::spawn(
        CollectorConfig {
            paths: paths2,
            home: None,
            homes: VendorHomes::default(),
            clock: clock.clock(),
        },
        writer_handle2,
    )
    .unwrap();
    let _ = collector2.scan().await.unwrap();
    writer_thread2.shut_down();
    assert!(matches!(
        collector2.scan().await,
        Err(CollectError::Stopped)
    ));
    collector_thread2.shut_down();
}

/// 10. A forked Claude session whose inherited prompt lives only on its ancestor's T3 thread
/// receives both itself and its ancestor in `T3Reader::messages(&sessions, own)`.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn forked_session_uses_ancestor_t3_messages_for_attribution() {
    let tmp = TempDir::new().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("siltbed"));
    let claude_home = tmp.path().join("claude");
    let t3_home = tmp.path().join("t3");

    let parent_uuid = "11111111-1111-4111-8111-111111111112";
    let child_uuid = "22222222-2222-4222-8222-222222222223";
    let proj_dir = claude_home.join("projects/-work-fork-t3");
    fs::create_dir_all(&proj_dir).unwrap();

    let parent_prompt = json!({
        "type": "user",
        "uuid": "u-parent-1",
        "sessionId": parent_uuid,
        "timestamp": "2026-12-22T09:00:05.000Z",
        "cwd": "/work/fork-t3",
        "entrypoint": "t3-code",
        "message": {"role": "user", "content": PHRASE}
    });
    fs::write(
        proj_dir.join(format!("{parent_uuid}.jsonl")),
        format!("{parent_prompt}\n"),
    )
    .unwrap();

    // Child forks from parent via `derived-from`, copies the ancestor prompt, and adds its own.
    let child_derived = json!({
        "type": "derived-from",
        "sessions": [{"id": parent_uuid, "type": "claude", "via": "fork"}]
    });
    let child_prompt = json!({
        "type": "user",
        "uuid": "u-child-2",
        "sessionId": child_uuid,
        "timestamp": "2026-12-22T09:05:00.000Z",
        "cwd": "/work/fork-t3",
        "entrypoint": "t3-code",
        "message": {"role": "user", "content": "Never skip clippy checks."}
    });
    fs::write(
        proj_dir.join(format!("{child_uuid}.jsonl")),
        format!("{child_derived}\n{parent_prompt}\n{child_prompt}\n"),
    )
    .unwrap();

    // Parent thread holds `PHRASE`; child thread only holds the child's own message.
    let t3_db = init_t3_db(&t3_home);
    insert_t3_project(&t3_db, "p1", "/work/fork-t3");
    insert_t3_thread(&t3_db, "th-parent", "p1", "Parent", "pt-parent", "{}");
    insert_t3_provider_thread(&t3_db, "pt-parent", "th-parent", "claudeAgent", parent_uuid);
    insert_t3_message(
        &t3_db,
        "m-parent",
        "th-parent",
        "2026-12-22T09:00:05.000Z",
        "user",
        "web",
        PHRASE,
    );

    insert_t3_thread(&t3_db, "th-child", "p1", "Child", "pt-child", "{}");
    insert_t3_provider_thread(&t3_db, "pt-child", "th-child", "claudeAgent", child_uuid);
    insert_t3_message(
        &t3_db,
        "m-child",
        "th-child",
        "2026-12-22T09:05:00.000Z",
        "user",
        "web",
        "Never skip clippy checks.",
    );

    let truth = TruthStore::open_or_init(&paths).unwrap();
    let (writer_handle, writer_thread) = writer::spawn(truth).unwrap();
    let clock = TestClock::new(1_797_930_400_000);
    let (collector, collector_thread) = collect::spawn(
        CollectorConfig {
            paths: paths.clone(),
            home: None,
            homes: VendorHomes {
                claude: Some(claude_home),
                t3: Some(t3_home),
                ..VendorHomes::default()
            },
            clock: clock.clock(),
        },
        writer_handle,
    )
    .unwrap();

    let _ = collector.scan().await.unwrap();
    // Both `u-parent-1` (matched via ancestor's T3 thread in `own`) and `u-child-2` are human!
    assert_eq!(
        event_authors_by_key(&paths, "claude_code"),
        vec![
            ("u-child-2".into(), "human".into(), "t3_user_web".into()),
            ("u-parent-1".into(), "human".into(), "t3_user_web".into()),
        ]
    );
    // Verify the child session itself is linked to the `human` reading of `u-parent-1` with `inherited = 1`.
    let child_links = sqlite_query_ro(
        &paths.store_db(),
        &format!(
            "SELECT e.dedupe_key, e.author_kind, e.author_basis, se.inherited
             FROM session_events se
             JOIN events e ON e.id = se.event_id
             WHERE se.session_id = {}
             ORDER BY e.dedupe_key;",
            sql_quote(derive_session_id("claude_code", child_uuid).as_str())
        ),
    );
    assert_eq!(
        child_links,
        "u-child-2|human|t3_user_web|0\nu-parent-1|human|t3_user_web|1\n"
    );

    collector_thread.shut_down();
    writer_thread.shut_down();
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn purged_project_rescan_does_not_recreate_project_or_accept_replayed_remember() {
    let tmp = TempDir::new().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("siltbed"));
    let codex_home = tmp.path().join("codex");
    let t3_home = tmp.path().join("t3");

    let sess_uuid = "019488a0-0001-7000-8000-00000000b101";
    let sessions_dir = codex_home
        .join("sessions")
        .join("2026")
        .join("12")
        .join("22");
    fs::create_dir_all(&sessions_dir).unwrap();
    let rollout_path = sessions_dir.join(format!("rollout-2026-12-22T09-00-00-{sess_uuid}.jsonl"));
    fs::write(
        &rollout_path,
        format!(
            "{}\n{}\n",
            codex_session_meta_line(sess_uuid, "/work/demo", "T3 Code"),
            codex_user_line(
                1,
                "usr-1",
                "2026-12-22T09:00:05.000Z",
                PHRASE,
                Some("msg-b1-1"),
            ),
        ),
    )
    .unwrap();

    let t3_db = init_t3_db(&t3_home);
    insert_t3_project(&t3_db, "proj-demo", "/work/demo");
    insert_t3_thread(&t3_db, "th-b1", "proj-demo", "Demo Thread", "pt-b1", "{}");
    insert_t3_provider_thread(&t3_db, "pt-b1", "th-b1", "codex", sess_uuid);
    insert_t3_message(
        &t3_db,
        "msg-b1-1",
        "th-b1",
        "2026-12-22T09:00:05.000Z",
        "user",
        "web",
        PHRASE,
    );

    let truth = TruthStore::open_or_init(&paths).unwrap();
    let identity = truth.identity().unwrap();
    let (writer_handle, writer_thread) = writer::spawn(truth).unwrap();
    let clock = TestClock::new(1_797_930_100_000);
    let (collector, collector_thread) = collect::spawn(
        CollectorConfig {
            paths: paths.clone(),
            home: None,
            homes: VendorHomes {
                codex: Some(codex_home),
                t3: Some(t3_home),
                ..VendorHomes::default()
            },
            clock: clock.clock(),
        },
        writer_handle.clone(),
    )
    .unwrap();

    let _ = collector.scan().await.unwrap();
    let ro = TruthStore::open_read_only(&paths.store_db()).unwrap();
    let project_id = ro
        .find_project(&ProjectIdentity {
            cwd: Some("/work/demo".into()),
            ..ProjectIdentity::default()
        })
        .unwrap()
        .expect("project must exist after initial scan");

    remember_verbatim_rule(
        &writer_handle,
        &project_id,
        "codex",
        sess_uuid,
        "rule/demo",
        PHRASE,
        clock.get(),
    )
    .await;

    // Hard-delete the entire project and finish purge cleanup.
    let purge_paths = paths.clone();
    let purge_pid = project_id.clone();
    let purge_now = clock.advance_ms(1_000);
    let id_for_idx = identity.clone();
    writer_handle
        .run(Priority::High, move |truth| {
            let outcome =
                truth.purge(&siltbed_store::PurgeTarget::Project(purge_pid), purge_now)?;
            assert!(matches!(outcome, siltbed_store::PurgeOutcome::Purged(_)));
            let (mut idx, _) = IndexStore::open(&purge_paths, &id_for_idx)?;
            let cleanup =
                siltbed_store::finish_purge(truth, &mut idx, &mut None, &purge_paths, purge_now)?;
            assert!(cleanup.complete);
            Ok(())
        })
        .await
        .unwrap();

    // Rescan with unchanged vendor logs and T3 DB.
    clock.advance_ms(1_000);
    let _ = collector.scan().await.unwrap();

    let aliases = sqlite_query_ro(
        &paths.store_db(),
        "SELECT kind, value FROM project_aliases;",
    );
    assert!(
        aliases.trim().is_empty(),
        "rescan must not re-register aliases for purged session; got: {aliases}"
    );
    let non_empty_names = sqlite_query_ro(
        &paths.store_db(),
        "SELECT id, name FROM projects WHERE name <> '';",
    );
    assert!(
        non_empty_names.trim().is_empty(),
        "rescan must not recreate named project; got: {non_empty_names}"
    );

    // Even if another project exists at `/work/demo` (e.g. opened by a new session), replaying
    // `remember` from the tombstoned session must return `RejectedPurged` with zero writes.
    let now_new = clock.advance_ms(1_000);
    let new_pid = writer_handle
        .run(Priority::High, move |truth| {
            match truth.ensure_project(
                &ProjectIdentity {
                    cwd: Some("/work/demo".into()),
                    ..ProjectIdentity::default()
                },
                now_new,
            )? {
                EnsureProjectOutcome::Resolved(r) => Ok(r.project_id),
                EnsureProjectOutcome::InvalidIdentity => {
                    panic!("unexpected ensure_project outcome: InvalidIdentity")
                }
            }
        })
        .await
        .unwrap();

    let replay_req = RememberRequest {
        actor: WriteActor::Agent,
        scope: Scope::Project,
        project_id: Some(new_pid.clone()),
        origin_project_id: Some(new_pid),
        lifecycle: Lifecycle::Durable,
        topic_key: Some("rule/demo".into()),
        memory_id: None,
        expected_version: None,
        supersedes_memory_id: None,
        supersede_decision: None,
        category: Category::Workflow,
        stance: Stance::Affirmed,
        title: "Rule rule/demo".into(),
        body: PHRASE.into(),
        reason: "User stated workflow rule".into(),
        quote: Some(PHRASE.into()),
        unverified_quote: None,
        refs: Vec::new(),
        provider: Some("codex".into()),
        native_session_id: Some(sess_uuid.into()),
        git_branch: None,
        confidence: 0.9,
        valid_from: None,
        valid_to: None,
        expires_at: None,
        idempotency_key: None,
        allow_global_policy_override: false,
    };
    let replay_now = clock.advance_ms(1_000);
    let outcome = writer_handle
        .run(Priority::High, move |truth| {
            truth.remember(&replay_req, replay_now)
        })
        .await
        .unwrap();
    assert_eq!(outcome, RememberOutcome::RejectedPurged);

    let versions = sqlite_query_ro(&paths.store_db(), "SELECT count(*) FROM memory_versions;");
    assert_eq!(versions.trim(), "0");

    collector_thread.shut_down();
    writer_thread.shut_down();
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn incremental_duplicate_user_message_with_conflicting_client_id_reattributes() {
    let tmp = TempDir::new().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("siltbed"));
    let codex_home = tmp.path().join("codex");
    let t3_home = tmp.path().join("t3");

    let sess_uuid = "019488a0-0001-7000-8000-00000000b201";
    let sessions_dir = codex_home
        .join("sessions")
        .join("2026")
        .join("12")
        .join("22");
    fs::create_dir_all(&sessions_dir).unwrap();
    let rollout_path = sessions_dir.join(format!("rollout-2026-12-22T09-00-00-{sess_uuid}.jsonl"));
    fs::write(
        &rollout_path,
        format!(
            "{}\n{}\n",
            codex_session_meta_line(sess_uuid, "/work/dup-b2", "T3 Code"),
            codex_user_line(
                1,
                "usr-1",
                "2026-12-22T09:00:05.000Z",
                PHRASE,
                Some("msg-001"),
            ),
        ),
    )
    .unwrap();

    // T3 holds two records with identical text: msg-001 (human) and msg-002 (agent).
    let t3_db = init_t3_db(&t3_home);
    insert_t3_project(&t3_db, "proj-b2", "/work/dup-b2");
    insert_t3_thread(&t3_db, "th-b2", "proj-b2", "Dup Thread", "pt-b2", "{}");
    insert_t3_provider_thread(&t3_db, "pt-b2", "th-b2", "codex", sess_uuid);
    insert_t3_message(
        &t3_db,
        "msg-001",
        "th-b2",
        "2026-12-22T09:00:05.000Z",
        "user",
        "web",
        PHRASE,
    );
    insert_t3_message(
        &t3_db,
        "msg-002",
        "th-b2",
        "2026-12-22T09:00:06.000Z",
        "agent",
        "server",
        PHRASE,
    );

    let truth = TruthStore::open_or_init(&paths).unwrap();
    let (writer_handle, writer_thread) = writer::spawn(truth).unwrap();
    let clock = TestClock::new(1_797_930_100_000);
    let (collector, collector_thread) = collect::spawn(
        CollectorConfig {
            paths: paths.clone(),
            home: None,
            homes: VendorHomes {
                codex: Some(codex_home),
                t3: Some(t3_home),
                ..VendorHomes::default()
            },
            clock: clock.clock(),
        },
        writer_handle.clone(),
    )
    .unwrap();

    let key_b2 = format!("{sess_uuid}:usr-1");
    let _ = collector.scan().await.unwrap();
    assert_eq!(
        event_authors_by_key(&paths, "codex"),
        vec![(key_b2.clone(), "human".into(), "t3_user_web".into())]
    );

    let ro = TruthStore::open_read_only(&paths.store_db()).unwrap();
    let project_id = ro
        .find_project(&ProjectIdentity {
            cwd: Some("/work/dup-b2".into()),
            ..ProjectIdentity::default()
        })
        .unwrap()
        .expect("project exists");
    remember_verbatim_rule(
        &writer_handle,
        &project_id,
        "codex",
        sess_uuid,
        "rule/b2",
        PHRASE,
        clock.get(),
    )
    .await;
    let _ = collector.scan().await.unwrap();
    assert_eq!(
        bootstrap_bases(&ro, &project_id, clock.get()),
        vec![EffectiveBasis::HumanVerbatim]
    );

    // Append a conflicting duplicate of `usr-1` with identical time/text but `client_id = msg-002`.
    // T3 database stays completely unchanged.
    {
        let mut f = OpenOptions::new().append(true).open(&rollout_path).unwrap();
        writeln!(
            f,
            "{}",
            codex_user_line(
                2,
                "usr-1",
                "2026-12-22T09:00:05.000Z",
                PHRASE,
                Some("msg-002"),
            )
        )
        .unwrap();
    }

    clock.advance_ms(1_000);
    let _ = collector.scan().await.unwrap();

    assert_eq!(
        event_authors_by_key(&paths, "codex"),
        vec![(key_b2, "unknown".into(), "t3_ambiguous".into())]
    );
    assert_eq!(
        bootstrap_bases(&ro, &project_id, clock.get()),
        Vec::<EffectiveBasis>::new(),
        "auto-promotion must be revoked after conflicting duplicate arrives"
    );

    collector_thread.shut_down();
    writer_thread.shut_down();
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn removed_t3_lineage_does_not_let_old_parent_attribute_child() {
    let tmp = TempDir::new().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("siltbed"));
    let codex_home = tmp.path().join("codex");
    let t3_home = tmp.path().join("t3");

    let parent_uuid = "019488a0-0001-7000-8000-00000000b301";
    let child_uuid = "019488a0-0001-7000-8000-00000000b302";
    let sessions_dir = codex_home
        .join("sessions")
        .join("2026")
        .join("12")
        .join("22");
    fs::create_dir_all(&sessions_dir).unwrap();
    let child_path = sessions_dir.join(format!("rollout-2026-12-22T09-00-00-{child_uuid}.jsonl"));
    // Native transcript declares NO parent session.
    fs::write(
        &child_path,
        format!(
            "{}\n{}\n",
            codex_session_meta_line(child_uuid, "/work/lineage-b3", "T3 Code"),
            codex_user_line(1, "usr-c1", "2026-12-22T09:00:05.000Z", PHRASE, None),
        ),
    )
    .unwrap();

    // T3 initially maps child -> parent via lineage; neither thread has a matching message yet.
    let t3_db = init_t3_db(&t3_home);
    insert_t3_project(&t3_db, "proj-b3", "/work/lineage-b3");
    insert_t3_thread(&t3_db, "th-parent", "proj-b3", "Parent", "pt-parent", "{}");
    insert_t3_provider_thread(&t3_db, "pt-parent", "th-parent", "codex", parent_uuid);
    insert_t3_thread(
        &t3_db,
        "th-child",
        "proj-b3",
        "Child",
        "pt-child",
        &json!({ "lineage": { "parentThreadId": "th-parent", "relationshipToParent": "subagent" } }).to_string(),
    );
    insert_t3_provider_thread(&t3_db, "pt-child", "th-child", "codex", child_uuid);

    let truth = TruthStore::open_or_init(&paths).unwrap();
    let (writer_handle, writer_thread) = writer::spawn(truth).unwrap();
    let clock = TestClock::new(1_797_930_100_000);
    let (collector, collector_thread) = collect::spawn(
        CollectorConfig {
            paths: paths.clone(),
            home: None,
            homes: VendorHomes {
                codex: Some(codex_home),
                t3: Some(t3_home),
                ..VendorHomes::default()
            },
            clock: clock.clock(),
        },
        writer_handle.clone(),
    )
    .unwrap();

    let key_b3 = format!("{child_uuid}:usr-c1");
    let _ = collector.scan().await.unwrap();
    assert_eq!(
        event_authors_by_key(&paths, "codex"),
        vec![(key_b3.clone(), "unknown".into(), "t3_unmatched".into())]
    );

    let ro = TruthStore::open_read_only(&paths.store_db()).unwrap();
    let project_id = ro
        .find_project(&ProjectIdentity {
            cwd: Some("/work/lineage-b3".into()),
            ..ProjectIdentity::default()
        })
        .unwrap()
        .expect("project exists");
    remember_verbatim_rule(
        &writer_handle,
        &project_id,
        "codex",
        child_uuid,
        "rule/b3",
        PHRASE,
        clock.get(),
    )
    .await;
    let _ = collector.scan().await.unwrap();
    assert_eq!(
        bootstrap_bases(&ro, &project_id, clock.get()),
        Vec::<EffectiveBasis>::new()
    );

    // T3 removes the lineage C -> P, and P now receives a matching human record.
    insert_t3_thread(&t3_db, "th-child", "proj-b3", "Child", "pt-child", "{}");
    insert_t3_message(
        &t3_db,
        "msg-p1",
        "th-parent",
        "2026-12-22T09:00:05.000Z",
        "user",
        "web",
        PHRASE,
    );

    clock.advance_ms(1_000);
    let _ = collector.scan().await.unwrap();

    assert_eq!(
        event_authors_by_key(&paths, "codex"),
        vec![(key_b3, "unknown".into(), "t3_unmatched".into())],
        "revoked T3 parent must not attribute child prompt"
    );
    assert_eq!(
        bootstrap_bases(&ro, &project_id, clock.get()),
        Vec::<EffectiveBasis>::new(),
        "memory must not be promoted via revoked T3 parent"
    );
    let stored_parent = sqlite_query_ro(
        &paths.store_db(),
        &format!(
            "SELECT COALESCE(parent_session_id, '') FROM sessions WHERE id = {};",
            sql_quote(derive_session_id("codex", child_uuid).as_str())
        ),
    );
    assert_eq!(
        stored_parent.trim(),
        "",
        "T3-supplemented parent_session_id must be cleared once T3 removes lineage"
    );

    collector_thread.shut_down();
    writer_thread.shut_down();
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn t3_lineage_switch_recomputes_inherited_and_attributes_from_new_parent() {
    let tmp = TempDir::new().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("siltbed"));
    let codex_home = tmp.path().join("codex");
    let t3_home = tmp.path().join("t3");

    let p1_uuid = "019488a0-0001-7000-8000-00000000b311";
    let p2_uuid = "019488a0-0001-7000-8000-00000000b312";
    let child_uuid = "019488a0-0001-7000-8000-00000000b313";
    let sessions_dir = codex_home
        .join("sessions")
        .join("2026")
        .join("12")
        .join("22");
    fs::create_dir_all(&sessions_dir).unwrap();

    // P1 has shared prompt `u-shared-1`, P2 has `u-shared-2`, child has both (no native parent).
    let phrase_p2 = "Always run clippy with deny warnings.";
    fs::write(
        sessions_dir.join(format!("rollout-2026-12-22T09-00-00-{p1_uuid}.jsonl")),
        format!(
            "{}\n{}\n",
            codex_session_meta_line(p1_uuid, "/work/switch-b3", "T3 Code"),
            codex_user_line(1, "u-shared-1", "2026-12-22T09:00:05.000Z", PHRASE, None),
        ),
    )
    .unwrap();
    fs::write(
        sessions_dir.join(format!("rollout-2026-12-22T09-01-00-{p2_uuid}.jsonl")),
        format!(
            "{}\n{}\n",
            codex_session_meta_line(p2_uuid, "/work/switch-b3", "T3 Code"),
            codex_user_line(1, "u-shared-2", "2026-12-22T09:01:05.000Z", phrase_p2, None),
        ),
    )
    .unwrap();
    fs::write(
        sessions_dir.join(format!("rollout-2026-12-22T09-02-00-{child_uuid}.jsonl")),
        format!(
            "{}\n{}\n{}\n",
            codex_session_meta_line(child_uuid, "/work/switch-b3", "T3 Code"),
            codex_user_line(1, "u-shared-1", "2026-12-22T09:00:05.000Z", PHRASE, None),
            codex_user_line(2, "u-shared-2", "2026-12-22T09:01:05.000Z", phrase_p2, None),
        ),
    )
    .unwrap();

    // T3 initially maps child -> P1; P1 has human PHRASE, P2 has human phrase_p2.
    let t3_db = init_t3_db(&t3_home);
    insert_t3_project(&t3_db, "proj-sw", "/work/switch-b3");
    insert_t3_thread(&t3_db, "th-p1", "proj-sw", "P1", "pt-p1", "{}");
    insert_t3_provider_thread(&t3_db, "pt-p1", "th-p1", "codex", p1_uuid);
    insert_t3_message(
        &t3_db,
        "msg-p1",
        "th-p1",
        "2026-12-22T09:00:05.000Z",
        "user",
        "web",
        PHRASE,
    );
    insert_t3_thread(&t3_db, "th-p2", "proj-sw", "P2", "pt-p2", "{}");
    insert_t3_provider_thread(&t3_db, "pt-p2", "th-p2", "codex", p2_uuid);
    insert_t3_message(
        &t3_db,
        "msg-p2",
        "th-p2",
        "2026-12-22T09:01:05.000Z",
        "user",
        "web",
        phrase_p2,
    );
    insert_t3_thread(
        &t3_db,
        "th-child",
        "proj-sw",
        "Child",
        "pt-child",
        &json!({ "lineage": { "parentThreadId": "th-p1", "relationshipToParent": "subagent" } })
            .to_string(),
    );
    insert_t3_provider_thread(&t3_db, "pt-child", "th-child", "codex", child_uuid);

    let truth = TruthStore::open_or_init(&paths).unwrap();
    let (writer_handle, writer_thread) = writer::spawn(truth).unwrap();
    let clock = TestClock::new(1_797_930_200_000);
    let (collector, collector_thread) = collect::spawn(
        CollectorConfig {
            paths: paths.clone(),
            home: None,
            homes: VendorHomes {
                codex: Some(codex_home),
                t3: Some(t3_home),
                ..VendorHomes::default()
            },
            clock: clock.clock(),
        },
        writer_handle,
    )
    .unwrap();

    let _ = collector.scan().await.unwrap();
    let child_sid = derive_session_id("codex", child_uuid);
    let p1_sid = derive_session_id("codex", p1_uuid);
    let p2_sid = derive_session_id("codex", p2_uuid);

    let child_meta = |paths: &SiltbedPaths| {
        sqlite_query_ro(
            &paths.store_db(),
            &format!(
                "SELECT COALESCE(parent_session_id, ''), parent_from_t3 FROM sessions WHERE id = {};",
                sql_quote(child_sid.as_str())
            ),
        )
    };
    let child_events = |paths: &SiltbedPaths| {
        sqlite_query_ro(
            &paths.store_db(),
            &format!(
                "SELECT e.dedupe_key, e.author_kind, e.author_basis
                 FROM session_events se JOIN events e ON e.id = se.event_id
                 WHERE se.session_id = {} ORDER BY e.dedupe_key;",
                sql_quote(child_sid.as_str())
            ),
        )
    };

    assert_eq!(child_meta(&paths).trim(), format!("{}|1", p1_sid.as_str()));
    assert_eq!(
        child_events(&paths),
        format!(
            "{child_uuid}:u-shared-1|human|t3_user_web\n{child_uuid}:u-shared-2|unknown|t3_unmatched\n"
        )
    );

    // Switch T3 lineage from P1 -> P2.
    insert_t3_thread(
        &t3_db,
        "th-child",
        "proj-sw",
        "Child",
        "pt-child",
        &json!({ "lineage": { "parentThreadId": "th-p2", "relationshipToParent": "subagent" } })
            .to_string(),
    );
    clock.advance_ms(1_000);
    let _ = collector.scan().await.unwrap();

    assert_eq!(child_meta(&paths).trim(), format!("{}|1", p2_sid.as_str()));
    assert_eq!(
        child_events(&paths),
        format!(
            "{child_uuid}:u-shared-1|unknown|t3_unmatched\n{child_uuid}:u-shared-2|human|t3_user_web\n"
        )
    );

    collector_thread.shut_down();
    writer_thread.shut_down();
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn transcript_declared_parent_is_unaffected_by_t3_lineage_changes() {
    let tmp = TempDir::new().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("siltbed"));
    let claude_home = tmp.path().join("claude");
    let t3_home = tmp.path().join("t3");

    let log_parent = "00000000-0000-4000-8000-00000000b321";
    let t3_parent = "00000000-0000-4000-8000-00000000b322";
    let child_uuid = "00000000-0000-4000-8000-00000000b323";
    let proj_dir = claude_home.join("projects").join("work-log-parent");
    fs::create_dir_all(&proj_dir).unwrap();

    let shared_prompt = json!({
        "type": "user",
        "uuid": "u-log-parent",
        "sessionId": log_parent,
        "timestamp": "2026-12-22T09:00:05.000Z",
        "cwd": "/work/log-parent",
        "entrypoint": "t3-code",
        "message": {"role": "user", "content": PHRASE}
    });
    fs::write(
        proj_dir.join(format!("{log_parent}.jsonl")),
        format!("{shared_prompt}\n"),
    )
    .unwrap();

    let child_derived = json!({
        "type": "derived-from",
        "sessions": [{"id": log_parent, "type": "claude", "via": "fork"}]
    });
    let child_only_prompt = json!({
        "type": "user",
        "uuid": "u-child-only",
        "sessionId": child_uuid,
        "timestamp": "2026-12-22T09:01:05.000Z",
        "cwd": "/work/log-parent",
        "entrypoint": "t3-code",
        "message": {"role": "user", "content": "Never ignore failing integration tests."}
    });
    fs::write(
        proj_dir.join(format!("{child_uuid}.jsonl")),
        format!("{child_derived}\n{shared_prompt}\n{child_only_prompt}\n"),
    )
    .unwrap();

    // T3 points child to a DIFFERENT parent (`t3_parent`) which holds a matching message for
    // `u-child-only`, while `log_parent` holds `PHRASE`. Transcript parent must win.
    let t3_db = init_t3_db(&t3_home);
    insert_t3_project(&t3_db, "proj-lp", "/work/log-parent");
    insert_t3_thread(&t3_db, "th-log-p", "proj-lp", "LogParent", "pt-log-p", "{}");
    insert_t3_provider_thread(&t3_db, "pt-log-p", "th-log-p", "claudeAgent", log_parent);
    insert_t3_message(
        &t3_db,
        "msg-lp",
        "th-log-p",
        "2026-12-22T09:00:05.000Z",
        "user",
        "web",
        PHRASE,
    );
    insert_t3_thread(&t3_db, "th-t3-p", "proj-lp", "T3Parent", "pt-t3-p", "{}");
    insert_t3_provider_thread(&t3_db, "pt-t3-p", "th-t3-p", "claudeAgent", t3_parent);
    insert_t3_message(
        &t3_db,
        "msg-t3p",
        "th-t3-p",
        "2026-12-22T09:01:05.000Z",
        "user",
        "web",
        "Never ignore failing integration tests.",
    );
    insert_t3_thread(
        &t3_db,
        "th-child",
        "proj-lp",
        "Child",
        "pt-child",
        &json!({ "lineage": { "parentThreadId": "th-t3-p", "relationshipToParent": "subagent" } })
            .to_string(),
    );
    insert_t3_provider_thread(&t3_db, "pt-child", "th-child", "claudeAgent", child_uuid);

    let truth = TruthStore::open_or_init(&paths).unwrap();
    let (writer_handle, writer_thread) = writer::spawn(truth).unwrap();
    let clock = TestClock::new(1_797_930_300_000);
    let (collector, collector_thread) = collect::spawn(
        CollectorConfig {
            paths: paths.clone(),
            home: None,
            homes: VendorHomes {
                claude: Some(claude_home),
                t3: Some(t3_home),
                ..VendorHomes::default()
            },
            clock: clock.clock(),
        },
        writer_handle,
    )
    .unwrap();

    let _ = collector.scan().await.unwrap();
    let child_sid = derive_session_id("claude_code", child_uuid);
    let log_parent_sid = derive_session_id("claude_code", log_parent);

    let assert_intact = || {
        let meta = sqlite_query_ro(
            &paths.store_db(),
            &format!(
                "SELECT COALESCE(parent_session_id, ''), parent_from_t3 FROM sessions WHERE id = {};",
                sql_quote(child_sid.as_str())
            ),
        );
        assert_eq!(meta.trim(), format!("{}|0", log_parent_sid.as_str()));

        let links = sqlite_query_ro(
            &paths.store_db(),
            &format!(
                "SELECT e.dedupe_key, e.author_kind, e.author_basis, se.inherited
                 FROM session_events se JOIN events e ON e.id = se.event_id
                 WHERE se.session_id = {} ORDER BY e.dedupe_key;",
                sql_quote(child_sid.as_str())
            ),
        );
        assert_eq!(
            links,
            "u-child-only|unknown|t3_unmatched|0\nu-log-parent|human|t3_user_web|1\n"
        );
    };
    assert_intact();

    // Removing T3 lineage must not clear or alter the transcript-declared parent or `inherited`.
    insert_t3_thread(&t3_db, "th-child", "proj-lp", "Child", "pt-child", "{}");
    clock.advance_ms(1_000);
    let _ = collector.scan().await.unwrap();
    assert_intact();

    collector_thread.shut_down();
    writer_thread.shut_down();
}
