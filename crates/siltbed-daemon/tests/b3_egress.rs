#![cfg(unix)]
#![allow(clippy::too_many_lines)]

//! End-to-end daemon integration tests for optional online embeddings, strict egress consent,
//! zero-connection guarantees, mid-flight interleaving, error fallback, and secret isolation
//! (`docs/MODULES_AND_ACCESS.md` §4.7).

use std::fmt::Write as _;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use siltbed_api::agent::AgentClient;
use siltbed_core::api::agent::{
    AgentContext, AgentRecallRequest, AgentRememberRequest, CallerIdentity,
};
use siltbed_core::api::backup::BackupOutcome;
use siltbed_core::api::human::{
    EmbeddingQueryState, EmbeddingState, EmbeddingStatus, HumanArchiveRequest, HumanBackupRequest,
    HumanEmbeddingConsentSetRequest, HumanPurgePlanRequest, HumanPurgeRequest, HumanRecallRequest,
};
use siltbed_core::api::memory::RememberOutcome;
use siltbed_core::api::purge::{PurgeOutcome, PurgePlanOutcome, PurgeTarget};
use siltbed_core::api::rpc::{BootstrapProjectSelector, ReadProjectSelector};
use siltbed_core::api::search::{RecallOutcome, RecallRequest};
use siltbed_core::ids::{MemoryId, ProjectId};
use siltbed_core::ingest::{NormalizedEvent, SourceCursor};
use siltbed_core::model::{
    AuthorKind, Category, Lifecycle, OriginKind, Scope, Stance, TranscriptRole,
};
use siltbed_core::paths::SiltbedPaths;
use siltbed_core::recall::{RecallLayer, RecallProjectFilter};
use siltbed_daemon::{BoundDaemon, DaemonConfig};
use siltbed_embed::config::{self, EmbeddingChoice};
use siltbed_embed::secrets;
use siltbed_human_api::HumanClient;
use siltbed_store::{
    EnsureProjectOutcome, IngestBatch, ProjectIdentity, SessionInput, TruthStore, restore_backup,
};
use tokio::sync::oneshot;

const DIMS: usize = 4;

/// Process-wide `tracing` event collector so error tests verify logs never contain plaintext,
/// API keys, echoed response bodies, or full endpoint URLs (§4.7).
struct LogBufferSubscriber {
    buf: Arc<Mutex<String>>,
}

struct FieldFmt<'a>(&'a mut String);

impl tracing::field::Visit for FieldFmt<'_> {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        let _ = write!(self.0, " {}={value:?}", field.name());
    }
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        let _ = write!(self.0, " {}={value}", field.name());
    }
}

impl tracing::Subscriber for LogBufferSubscriber {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        let mut line = format!(
            "[{} {}]",
            event.metadata().level(),
            event.metadata().target()
        );
        event.record(&mut FieldFmt(&mut line));
        line.push('\n');
        if let Ok(mut guard) = self.buf.lock() {
            guard.push_str(&line);
        }
    }
    fn enter(&self, _span: &tracing::span::Id) {}
    fn exit(&self, _span: &tracing::span::Id) {}
}

fn log_buffer() -> &'static Arc<Mutex<String>> {
    static BUF: OnceLock<Arc<Mutex<String>>> = OnceLock::new();
    BUF.get_or_init(|| {
        let buf = Arc::new(Mutex::new(String::new()));
        let _ = tracing::subscriber::set_global_default(LogBufferSubscriber {
            buf: Arc::clone(&buf),
        });
        buf
    })
}

fn log_cursor() -> usize {
    log_buffer().lock().unwrap().len()
}

fn logs_since(cursor: usize) -> String {
    let guard = log_buffer().lock().unwrap();
    guard.get(cursor..).unwrap_or("").to_owned()
}

#[derive(Clone)]
enum ServerBehavior {
    Ok,
    Redirect,
    Slow(Duration),
    Oversized,
    MissingIndex,
    WrongDims,
    ZeroVector,
    Echo400 { echo: String },
    RateLimit429 { retry_after_secs: u64, echo: String },
    RejectMatchingSubstring { needle: String },
}

struct PauseOnce {
    armed: bool,
    entered: Option<mpsc::Sender<()>>,
    release: Option<mpsc::Receiver<()>>,
}

struct FakeEmbedServer {
    base_url: String,
    connections: Arc<AtomicUsize>,
    received_bytes: Arc<Mutex<Vec<u8>>>,
    behavior: Arc<Mutex<ServerBehavior>>,
    pause_once: Arc<Mutex<Option<PauseOnce>>>,
    stop: Arc<AtomicBool>,
    addr: std::net::SocketAddr,
    thread: Option<thread::JoinHandle<()>>,
}

impl FakeEmbedServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();

        let connections = Arc::new(AtomicUsize::new(0));
        let received_bytes = Arc::new(Mutex::new(Vec::new()));
        let behavior = Arc::new(Mutex::new(ServerBehavior::Ok));
        let pause_once: Arc<Mutex<Option<PauseOnce>>> = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));

        let conn_c = Arc::clone(&connections);
        let recv_c = Arc::clone(&received_bytes);
        let beh_c = Arc::clone(&behavior);
        let pause_c = Arc::clone(&pause_once);
        let stop_c = Arc::clone(&stop);

        let thread = thread::spawn(move || {
            while !stop_c.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        if stop_c.load(Ordering::Acquire) {
                            break;
                        }
                        conn_c.fetch_add(1, Ordering::SeqCst);
                        handle_connection(stream, &recv_c, &beh_c, &pause_c);
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            base_url: format!("http://{addr}/v1"),
            connections,
            received_bytes,
            behavior,
            pause_once,
            stop,
            addr,
            thread: Some(thread),
        }
    }

    fn connection_count(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }

    fn received_string(&self) -> String {
        let bytes = self.received_bytes.lock().unwrap();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    fn set_behavior(&self, behavior: ServerBehavior) {
        *self.behavior.lock().unwrap() = behavior;
    }

    fn arm_pause_next_request(&self) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        *self.pause_once.lock().unwrap() = Some(PauseOnce {
            armed: true,
            entered: Some(entered_tx),
            release: Some(release_rx),
        });
        (entered_rx, release_tx)
    }
}

impl Drop for FakeEmbedServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn handle_connection(
    mut stream: TcpStream,
    received_bytes: &Arc<Mutex<Vec<u8>>>,
    behavior: &Arc<Mutex<ServerBehavior>>,
    pause_once: &Arc<Mutex<Option<PauseOnce>>>,
) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let mut req_buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let mut header_end = None;
    let mut content_len = None;
    loop {
        match stream.read(&mut tmp) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                req_buf.extend_from_slice(&tmp[..n]);
                if header_end.is_none()
                    && let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    header_end = Some(pos + 4);
                    let hdr = String::from_utf8_lossy(&req_buf[..pos]);
                    for line in hdr.lines() {
                        if let Some((k, v)) = line.split_once(':')
                            && k.eq_ignore_ascii_case("content-length")
                        {
                            content_len = v.trim().parse::<usize>().ok();
                        }
                    }
                }
                if let Some(hend) = header_end
                    && req_buf.len() >= hend + content_len.unwrap_or(0)
                {
                    break;
                }
            }
        }
    }

    received_bytes.lock().unwrap().extend_from_slice(&req_buf);

    let pause_pair = {
        let mut slot = pause_once.lock().unwrap();
        if let Some(p) = slot.as_mut()
            && p.armed
        {
            p.armed = false;
            Some((p.entered.take(), p.release.take()))
        } else {
            None
        }
    };
    if let Some((Some(entered), Some(release))) = pause_pair {
        let _ = entered.send(());
        let _ = release.recv_timeout(Duration::from_secs(10));
    }

    let body_slice = header_end.map_or(&[][..], |h| &req_buf[h..]);
    let inputs: Vec<String> = serde_json::from_slice::<serde_json::Value>(body_slice)
        .ok()
        .and_then(|v| v.get("input")?.as_array().cloned())
        .map(|arr| {
            arr.into_iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();

    let beh = behavior.lock().unwrap().clone();
    let response = match beh {
        ServerBehavior::Ok => ok_embeddings_response(&inputs),
        ServerBehavior::Redirect => {
            b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:9/redirected\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
        }
        ServerBehavior::Slow(dur) => {
            thread::sleep(dur);
            ok_embeddings_response(&inputs)
        }
        ServerBehavior::Oversized => {
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                100 * 1024 * 1024
            )
            .into_bytes()
        }
        ServerBehavior::MissingIndex => {
            let body = r#"{"data":[{"index":99,"embedding":[1.0,0.0,0.0,0.0]}]}"#;
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .into_bytes()
        }
        ServerBehavior::WrongDims => {
            let body = r#"{"data":[{"index":0,"embedding":[1.0,0.0]}]}"#;
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .into_bytes()
        }
        ServerBehavior::ZeroVector => {
            let body = r#"{"data":[{"index":0,"embedding":[0.0,0.0,0.0,0.0]}]}"#;
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .into_bytes()
        }
        ServerBehavior::Echo400 { echo } => format!(
            "HTTP/1.1 400 Bad Request\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{echo}",
            echo.len()
        )
        .into_bytes(),
        ServerBehavior::RateLimit429 {
            retry_after_secs,
            echo,
        } => format!(
            "HTTP/1.1 429 Too Many Requests\r\nRetry-After: {retry_after_secs}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{echo}",
            echo.len()
        )
        .into_bytes(),
        ServerBehavior::RejectMatchingSubstring { needle } => {
            if inputs.iter().any(|s| s.contains(&needle)) {
                b"HTTP/1.1 400 Bad Request\r\nContent-Length: 3\r\nConnection: close\r\n\r\nbad"
                    .to_vec()
            } else {
                ok_embeddings_response(&inputs)
            }
        }
    };
    let _ = stream.write_all(&response);
    let _ = stream.flush();
}

fn ok_embeddings_response(inputs: &[String]) -> Vec<u8> {
    // Return items in reversed order to also exercise `index` alignment end-to-end.
    let items: Vec<serde_json::Value> = inputs
        .iter()
        .enumerate()
        .rev()
        .map(|(idx, text)| {
            let emb = deterministic_vec(text);
            serde_json::json!({ "index": idx, "embedding": emb })
        })
        .collect();
    let body = serde_json::json!({ "data": items }).to_string();
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

fn deterministic_vec(text: &str) -> [f32; DIMS] {
    let lower = text.to_ascii_lowercase();
    if lower.contains("wal") || lower.contains("sqlite") || lower.contains("durability") {
        [1.0, 0.0, 0.0, 0.0]
    } else if lower.contains("allowed") {
        [0.0, 1.0, 0.0, 0.0]
    } else {
        [0.0, 0.0, 1.0, 0.0]
    }
}

fn write_remote_config(
    paths: &SiltbedPaths,
    base_url: &str,
    model: &str,
    max_tokens: usize,
    api_key: Option<&str>,
) -> String {
    fs::create_dir_all(paths.root()).unwrap();
    let key_line = api_key
        .map(|k| format!("api_key = \"file:{k}\"\n"))
        .unwrap_or_default();
    let text = format!(
        "version = 1\n\n[retrieval]\nembedding = \"remote\"\n\n[embedding.remote]\nkind = \"openai-compatible\"\nbase_url = \"{base_url}\"\nmodel = \"{model}\"\ndimensions = {DIMS}\nmin_similarity = 0.5\nmax_tokens = {max_tokens}\n{key_line}"
    );
    fs::write(paths.config_file(), &text).unwrap();
    fs::set_permissions(paths.config_file(), fs::Permissions::from_mode(0o600)).unwrap();
    match config::parse(&text) {
        EmbeddingChoice::OpenAiCompatible(cfg) => cfg.spec().id(),
        other => panic!("unexpected config parse: {other:?}"),
    }
}

struct RunningDaemon {
    human: HumanClient,
    agent: AgentClient,
    shutdown_tx: Option<oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl RunningDaemon {
    async fn start(paths: SiltbedPaths, clock_ms: Arc<AtomicI64>) -> Self {
        let clock = Arc::clone(&clock_ms);
        let cfg = DaemonConfig::new(paths.clone())
            .with_clock(Arc::new(move || clock.load(Ordering::SeqCst)))
            .with_vector_min_pending(1)
            .with_vector_max_wait(Duration::from_millis(50))
            .with_vector_remote_rest(Duration::from_millis(10))
            .with_vector_retry_bounds(Duration::from_secs(60), Duration::from_secs(3600))
            .with_vector_query_timeout(Duration::from_millis(300))
            .with_vector_query_retry_bounds(Duration::from_millis(50), Duration::from_millis(200));

        let bound = BoundDaemon::bind_with_config(cfg).unwrap();
        let (tx, rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            let _ = bound
                .serve_until(async {
                    let _ = rx.await;
                })
                .await;
        });
        let human = HumanClient::new(paths.clone());
        let agent = AgentClient::new(paths.clone());

        // Wait until daemon answers `/v1/hello` and index is ready.
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(st) = human.status().await
                && st.index_ready
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }

        Self {
            human,
            agent,
            shutdown_tx: Some(tx),
            task: Some(task),
        }
    }

    async fn stop(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

async fn wait_embedding(
    human: &HumanClient,
    pred: impl Fn(&EmbeddingStatus) -> bool,
) -> EmbeddingStatus {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let st = human.embedding().await.unwrap();
        if pred(&st) {
            return st;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for embedding status; last={st:?}"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

fn agent_ctx(cwd: &str) -> AgentContext {
    AgentContext {
        provider: "claude_code".into(),
        native_session_id: None,
        t3_thread_id: None,
        cwd: Some(cwd.into()),
        git_remote: None,
        git_common_dir: None,
        git_branch: None,
    }
}

fn caller_for(cwd: &str) -> CallerIdentity {
    CallerIdentity {
        cwd: Some(cwd.into()),
        git_remote: None,
        git_common_dir: None,
    }
}

async fn remember_project_mem(agent: &AgentClient, cwd: &str, title: &str, body: &str) -> MemoryId {
    let out = agent
        .remember(&AgentRememberRequest {
            context: agent_ctx(cwd),
            scope: Scope::Project,
            project: BootstrapProjectSelector::Current,
            lifecycle: Lifecycle::Durable,
            topic_key: None,
            memory_id: None,
            expected_version: None,
            supersedes_memory_id: None,
            category: Category::Fact,
            stance: Stance::Affirmed,
            title: title.into(),
            body: body.into(),
            reason: "test".into(),
            quote: None,
            refs: vec![],
            confidence: 1.0,
            valid_from: None,
            valid_to: None,
            expires_at: None,
            idempotency_key: None,
        })
        .await
        .unwrap();
    match out {
        RememberOutcome::Written { state, .. } => state.memory_id,
        other => panic!("unexpected remember outcome: {other:?}"),
    }
}

fn sqlite3_exec(db_path: &Path, sql: &str) {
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

fn find_project_id_by_cwd(paths: &SiltbedPaths, cwd: &str) -> ProjectId {
    let ro = TruthStore::open_read_only(&paths.store_db()).unwrap();
    ro.find_project(&ProjectIdentity {
        cwd: Some(cwd.into()),
        ..ProjectIdentity::default()
    })
    .unwrap()
    .expect("project exists")
}

#[tokio::test]
async fn zero_connections_when_unconfigured_unconsented_wrong_spec_revoked_and_restored() {
    let dir = tempfile::Builder::new()
        .prefix("sbe4z")
        .tempdir_in("/tmp")
        .unwrap();
    let paths = SiltbedPaths::from_root(dir.path().join("s"));
    let clock = Arc::new(AtomicI64::new(1_700_000_000_000));
    let server = FakeEmbedServer::start();

    // 1. No config at all -> zero connections.
    let daemon = RunningDaemon::start(paths.clone(), Arc::clone(&clock)).await;
    let cwd = "/work/egress-zero";
    let _m1 = remember_project_mem(
        &daemon.agent,
        cwd,
        "Baseline memory",
        "PROVE_PATH_CANARY sqlite durability",
    )
    .await;
    let proj_id = find_project_id_by_cwd(&paths, cwd);

    let st = daemon.human.embedding().await.unwrap();
    assert_eq!(st, EmbeddingStatus::off());
    assert_eq!(server.connection_count(), 0);

    // 2. Configured online provider with NO consent -> AwaitingConsent, zero connections.
    let spec_id = write_remote_config(&paths, &server.base_url, "model-a", 1024, None);
    let st = daemon.human.embedding_reload().await.unwrap();
    assert_eq!(st.state, EmbeddingState::AwaitingConsent);
    assert!(st.remote.as_ref().is_some_and(|r| !r.consented));

    let recall_no_consent = daemon
        .agent
        .recall(&AgentRecallRequest {
            context: agent_ctx(cwd),
            queries: vec!["sqlite".into()],
            layer: RecallLayer::All,
            project: ReadProjectSelector::Current,
            after: None,
            before: None,
            as_of: None,
            include_current_session: true,
            limit: 10,
            cursor: None,
            caller: Some(caller_for(cwd)),
        })
        .await
        .unwrap();
    assert!(matches!(
        recall_no_consent,
        RecallOutcome::Ok(ref r) if r.semantic == Some(false)
    ));
    assert_eq!(
        server.connection_count(),
        0,
        "must make zero TCP connections without consent"
    );

    // 3. Consent granted for a DIFFERENT spec_id -> still AwaitingConsent, zero connections.
    let other_spec_id = "f".repeat(64);
    assert_ne!(other_spec_id, spec_id);
    daemon
        .human
        .embedding_consent_set(&HumanEmbeddingConsentSetRequest {
            spec_id: other_spec_id,
            endpoint: server.base_url.clone(),
            model: "other-model".into(),
            project_ids: vec![proj_id.clone()],
            include_events: true,
            expected_revision: None,
        })
        .await
        .unwrap();
    let st = wait_embedding(&daemon.human, |s| {
        s.state == EmbeddingState::AwaitingConsent
    })
    .await;
    assert!(st.remote.as_ref().is_some_and(|r| !r.consented));
    let _ = daemon
        .agent
        .recall(&AgentRecallRequest {
            context: agent_ctx(cwd),
            queries: vec!["sqlite".into()],
            layer: RecallLayer::All,
            project: ReadProjectSelector::Current,
            after: None,
            before: None,
            as_of: None,
            include_current_session: true,
            limit: 10,
            cursor: None,
            caller: Some(caller_for(cwd)),
        })
        .await
        .unwrap();
    assert_eq!(
        server.connection_count(),
        0,
        "must make zero TCP connections when consent spec_id differs"
    );

    // 4. Grant consent for THIS spec_id -> proves the pipeline IS live and sends PROVE_PATH_CANARY!
    daemon
        .human
        .embedding_consent_set(&HumanEmbeddingConsentSetRequest {
            spec_id: spec_id.clone(),
            endpoint: server.base_url.clone(),
            model: "model-a".into(),
            project_ids: vec![proj_id.clone()],
            include_events: false,
            expected_revision: None,
        })
        .await
        .unwrap();
    let st = wait_embedding(&daemon.human, |s| {
        s.state == EmbeddingState::Idle && s.entities_stored == 1
    })
    .await;
    assert!(
        st.remote
            .as_ref()
            .is_some_and(|r| r.consented && r.requests_sent >= 1)
    );
    assert!(server.received_string().contains("PROVE_PATH_CANARY"));
    assert!(server.connection_count() >= 1);

    // Take a verified backup while consent is active (for step 6 below).
    let backup_resp = daemon
        .human
        .backup(&HumanBackupRequest::default())
        .await
        .unwrap();
    let BackupOutcome::Created(backup_info) = backup_resp.outcome else {
        panic!("expected backup created");
    };

    // 5. Revoke consent -> zero new connections even on new memory + recall.
    daemon.human.embedding_consent_revoke().await.unwrap();
    let st = wait_embedding(&daemon.human, |s| {
        s.state == EmbeddingState::AwaitingConsent
    })
    .await;
    assert!(st.remote.as_ref().is_some_and(|r| !r.consented));

    let conns_after_revoke = server.connection_count();
    let _m2 = remember_project_mem(
        &daemon.agent,
        cwd,
        "After revoke",
        "AFTER_REVOKE_NEVER_SENT sqlite",
    )
    .await;
    let recall_revoked = daemon
        .agent
        .recall(&AgentRecallRequest {
            context: agent_ctx(cwd),
            queries: vec!["sqlite".into()],
            layer: RecallLayer::All,
            project: ReadProjectSelector::Current,
            after: None,
            before: None,
            as_of: None,
            include_current_session: true,
            limit: 10,
            cursor: None,
            caller: Some(caller_for(cwd)),
        })
        .await
        .unwrap();
    assert!(matches!(
        recall_revoked,
        RecallOutcome::Ok(ref r) if r.semantic == Some(false)
    ));
    assert_eq!(
        server.connection_count(),
        conns_after_revoke,
        "zero new TCP connections after revoke"
    );
    assert!(!server.received_string().contains("AFTER_REVOKE_NEVER_SENT"));

    // 6. Restore the backup that had active consent -> consent MUST be voided, zero new connections!
    daemon.stop().await;
    restore_backup(&paths, &backup_info.path, 1_700_000_005_000).unwrap();

    let conns_before_restart = server.connection_count();
    let daemon2 = RunningDaemon::start(paths.clone(), Arc::clone(&clock)).await;
    let st2 = wait_embedding(&daemon2.human, |s| {
        s.state == EmbeddingState::AwaitingConsent
    })
    .await;
    assert!(st2.remote.as_ref().is_some_and(|r| !r.consented));
    let _ = daemon2
        .agent
        .recall(&AgentRecallRequest {
            context: agent_ctx(cwd),
            queries: vec!["sqlite".into()],
            layer: RecallLayer::All,
            project: ReadProjectSelector::Current,
            after: None,
            before: None,
            as_of: None,
            include_current_session: true,
            limit: 10,
            cursor: None,
            caller: Some(caller_for(cwd)),
        })
        .await
        .unwrap();
    assert_eq!(
        server.connection_count(),
        conns_before_restart,
        "zero TCP connections after restoring a backup that previously had consent"
    );
    daemon2.stop().await;
}

#[tokio::test]
async fn strict_egress_boundaries_filter_all_disallowed_entities_and_queries_while_sending_allowed()
{
    let dir = tempfile::Builder::new()
        .prefix("sbe4b")
        .tempdir_in("/tmp")
        .unwrap();
    let paths = SiltbedPaths::from_root(dir.path().join("s"));
    let clock = Arc::new(AtomicI64::new(1_700_000_000_000));
    let server = FakeEmbedServer::start();

    let cwd_allowed = "/work/proj-allowed";
    let cwd_denied = "/work/proj-denied";
    let cwd_no_egress = "/work/proj-no-egress";
    let cwd_old_merged = "/work/proj-old-merged";
    let fabricated_secret = ["sk-", "demo-key-", "A1b2C3d4E5f6G7h8I9j0K1l2M3n4"].concat();

    // Seed store directly before daemon starts so we can populate all edge cases cleanly.
    let p_allowed = {
        let mut truth = TruthStore::open_or_init_at(&paths, 1_000).unwrap();
        let mk_proj = |store: &mut TruthStore, cwd: &str| -> ProjectId {
            match store
                .ensure_project(
                    &ProjectIdentity {
                        cwd: Some(cwd.into()),
                        ..ProjectIdentity::default()
                    },
                    1_000,
                )
                .unwrap()
            {
                EnsureProjectOutcome::Resolved(r) => r.project_id,
                EnsureProjectOutcome::InvalidIdentity => panic!("invalid"),
            }
        };
        let p_allowed = mk_proj(&mut truth, cwd_allowed);
        let p_denied = mk_proj(&mut truth, cwd_denied);
        let p_no_egress = mk_proj(&mut truth, cwd_no_egress);
        let p_old_merged = mk_proj(&mut truth, cwd_old_merged);

        // Mark `p_no_egress`, merge `p_old_merged -> p_allowed`, add `unsorted` project.
        sqlite3_exec(
            &paths.store_db(),
            &format!(
                "UPDATE projects SET no_egress = 1 WHERE id = '{}';
                 UPDATE projects SET merged_into = '{}' WHERE id = '{}';
                 INSERT INTO projects(id, name, kind, no_egress, allow_l1_sync, created_at)
                 VALUES ('proj-unsorted', 'Unsorted', 'unsorted', 1, 0, 1000);",
                p_no_egress.as_str(),
                p_allowed.as_str(),
                p_old_merged.as_str(),
            ),
        );

        let write_mem = |store: &mut TruthStore,
                         scope: Scope,
                         pid: Option<ProjectId>,
                         origin: Option<ProjectId>,
                         title: &str,
                         body: &str|
         -> MemoryId {
            match store
                .remember(
                    &siltbed_store::RememberRequest {
                        actor: siltbed_core::trust::WriteActor::Human,
                        scope,
                        project_id: pid,
                        origin_project_id: origin,
                        lifecycle: Lifecycle::Durable,
                        topic_key: None,
                        memory_id: None,
                        expected_version: None,
                        supersedes_memory_id: None,
                        supersede_decision: None,
                        category: Category::Fact,
                        stance: Stance::Affirmed,
                        title: title.into(),
                        body: body.into(),
                        reason: "seed".into(),
                        quote: None,
                        unverified_quote: None,
                        refs: vec![],
                        provider: Some("cli".into()),
                        native_session_id: None,
                        git_branch: None,
                        confidence: 1.0,
                        valid_from: None,
                        valid_to: None,
                        expires_at: None,
                        idempotency_key: None,
                        allow_global_policy_override: false,
                    },
                    2_000,
                )
                .unwrap()
            {
                RememberOutcome::Written { state, .. } => state.memory_id,
                other => panic!("unexpected: {other:?}"),
            }
        };

        let _ = write_mem(
            &mut truth,
            Scope::Project,
            Some(p_allowed.clone()),
            Some(p_allowed.clone()),
            "Allowed memo",
            "ALLOWED_MEM_CANARY sqlite wal durability",
        );
        let _ = write_mem(
            &mut truth,
            Scope::Project,
            Some(p_denied.clone()),
            Some(p_denied.clone()),
            "Denied memo",
            "DENIED_PROJ_CANARY",
        );
        let _ = write_mem(
            &mut truth,
            Scope::Project,
            Some(p_no_egress.clone()),
            Some(p_no_egress),
            "No egress memo",
            "NO_EGRESS_CANARY",
        );
        let p_unsorted = ProjectId::from_raw("proj-unsorted");
        let _ = write_mem(
            &mut truth,
            Scope::Project,
            Some(p_unsorted.clone()),
            Some(p_unsorted),
            "Unsorted memo",
            "UNSORTED_CANARY",
        );
        let _ = write_mem(
            &mut truth,
            Scope::Global,
            None,
            None,
            "Global no origin",
            "UNKNOWN_ORIGIN_CANARY",
        );
        let _ = write_mem(
            &mut truth,
            Scope::Project,
            Some(p_old_merged.clone()),
            Some(p_old_merged),
            "Old merged memo",
            "OLD_MERGED_CANARY",
        );
        let m_secret = write_mem(
            &mut truth,
            Scope::Project,
            Some(p_allowed.clone()),
            Some(p_allowed.clone()),
            "Legacy secret memo",
            "SECRET_MEM_CANARY placeholder",
        );

        // Ingest events: allowed, denied, and shared across allowed+denied.
        let ingest_one =
            |store: &mut TruthStore, pid: &ProjectId, sid: &str, cwd: &str, dk: &str, txt: &str| {
                let out = store
                    .ingest_batch(
                        &IngestBatch {
                            provider: "claude_code".into(),
                            locator: format!("/fake/{sid}.jsonl"),
                            expected_cursor: None,
                            next_cursor: SourceCursor {
                                byte_offset: 10,
                                item: 0,
                            },
                            fingerprint: Some("0123456789abcdef".into()),
                            parser_version: 1,
                            author_rule_version: 1,
                            file: None,
                            reread: false,
                            sessions: vec![SessionInput {
                                native_session_id: sid.into(),
                                project_id: Some(pid.clone()),
                                parent_native_session_id: None,
                                parent_from_t3: false,
                                title: None,
                                cwd: Some(cwd.into()),
                                vendor_meta: None,
                                started_at: Some(3_000),
                                last_event_at: Some(3_000),
                            }],
                            events: vec![NormalizedEvent {
                                provider: "claude_code".into(),
                                native_session_id: sid.into(),
                                dedupe_key: dk.into(),
                                native_event_id: None,
                                ordinal: 0,
                                role: TranscriptRole::User,
                                author_kind: AuthorKind::Human,
                                author_basis: "test".into(),
                                author_rule_version: 1,
                                origin_kind: OriginKind::Direct,
                                text: txt.into(),
                                quoted_spans: vec![],
                                t3_quoted_spans: vec![],
                                actions: vec![],
                                vendor_meta: serde_json::json!({}),
                                parser_version: 1,
                                occurred_at: Some(3_000),
                            }],
                            issues: vec![],
                        },
                        3_000,
                    )
                    .unwrap();
                match out {
                    siltbed_store::IngestOutcome::Applied(r) => r.affected_event_ids[0].clone(),
                    other => panic!("unexpected ingest: {other:?}"),
                }
            };

        let _ev_allowed = ingest_one(
            &mut truth,
            &p_allowed,
            "s-allow",
            cwd_allowed,
            "dk-allow",
            "ALLOWED_EVENT_CANARY wal notes",
        );
        let ev_denied = ingest_one(
            &mut truth,
            &p_denied,
            "s-deny",
            cwd_denied,
            "dk-deny",
            "DENIED_EVENT_CANARY",
        );
        let _ev_shared_1 = ingest_one(
            &mut truth,
            &p_allowed,
            "s-sh1",
            cwd_allowed,
            "dk-shared",
            "SHARED_EVENT_CANARY",
        );
        let _ev_shared_2 = ingest_one(
            &mut truth,
            &p_denied,
            "s-sh2",
            cwd_denied,
            "dk-shared",
            "SHARED_EVENT_CANARY",
        );

        let m_bad_ev = write_mem(
            &mut truth,
            Scope::Project,
            Some(p_allowed.clone()),
            Some(p_allowed.clone()),
            "Bad evidence memo",
            "BAD_EVIDENCE_CANARY",
        );
        drop(truth);

        // Inject secret into legacy memory row and link `m_bad_ev` evidence to `ev_denied`.
        sqlite3_exec(
            &paths.store_db(),
            &format!(
                "DROP TRIGGER memory_versions_immutable;
                 UPDATE memory_versions
                 SET body = 'SECRET_MEM_CANARY key={fabricated_secret}'
                 WHERE memory_id = '{}';
                 INSERT INTO memory_evidence(version_id, ord, quote, event_id, source_state)
                 SELECT head_version_id, 0, 'DENIED_EVENT_CANARY', '{}', 'pending'
                 FROM memories
                 WHERE id = '{}';",
                m_secret.as_str(),
                ev_denied.as_str(),
                m_bad_ev.as_str(),
            ),
        );
        p_allowed
    };

    let spec_id = write_remote_config(&paths, &server.base_url, "embed-v1", 2048, None);
    let daemon = RunningDaemon::start(paths.clone(), Arc::clone(&clock)).await;

    // Grant consent for `p_allowed` with conversations enabled.
    daemon
        .human
        .embedding_consent_set(&HumanEmbeddingConsentSetRequest {
            spec_id,
            endpoint: server.base_url.clone(),
            model: "embed-v1".into(),
            project_ids: vec![p_allowed.clone()],
            include_events: true,
            expected_revision: None,
        })
        .await
        .unwrap();

    let st = wait_embedding(&daemon.human, |s| {
        s.state == EmbeddingState::Idle
            && s.entities_stored == 2
            && s.pending_memories == 0
            && s.pending_events == 0
    })
    .await;
    let remote = st.remote.as_ref().expect("remote status present");
    assert_eq!(remote.withheld_secret, 1);
    assert!(remote.withheld_unapproved >= 7);

    let received = server.received_string();
    assert!(received.contains("ALLOWED_MEM_CANARY"));
    assert!(received.contains("ALLOWED_EVENT_CANARY"));
    for forbidden in [
        "DENIED_PROJ_CANARY",
        "NO_EGRESS_CANARY",
        "UNSORTED_CANARY",
        "UNKNOWN_ORIGIN_CANARY",
        "OLD_MERGED_CANARY",
        "SHARED_EVENT_CANARY",
        "DENIED_EVENT_CANARY",
        "BAD_EVIDENCE_CANARY",
        "SECRET_MEM_CANARY",
        fabricated_secret.as_str(),
        "[REDACTED",
    ] {
        assert!(
            !received.contains(forbidden),
            "forbidden text `{forbidden}` leaked into remote HTTP request bytes"
        );
    }

    // Verify query path works for allowed project, then stays at ZERO new connections for every
    // disallowed query context!
    let before_ok_query = server.connection_count();
    let ok_recall = daemon
        .agent
        .recall(&AgentRecallRequest {
            context: agent_ctx(cwd_allowed),
            queries: vec!["ALLOWED_QUERY_CANARY sqlite".into()],
            layer: RecallLayer::All,
            project: ReadProjectSelector::Current,
            after: None,
            before: None,
            as_of: None,
            include_current_session: true,
            limit: 10,
            cursor: None,
            caller: Some(caller_for(cwd_allowed)),
        })
        .await
        .unwrap();
    assert!(matches!(
        ok_recall,
        RecallOutcome::Ok(ref r) if r.semantic == Some(true)
    ));
    assert_eq!(server.connection_count(), before_ok_query + 1);
    assert!(server.received_string().contains("ALLOWED_QUERY_CANARY"));

    let p_denied = find_project_id_by_cwd(&paths, cwd_denied);
    let conns_frozen = server.connection_count();
    let secret_query = format!("SECRET_QUERY_CANARY {fabricated_secret}");

    // 1. Disallowed caller project
    let _ = daemon
        .agent
        .recall(&AgentRecallRequest {
            context: agent_ctx(cwd_denied),
            queries: vec!["BLOCKED_Q1 sqlite".into()],
            layer: RecallLayer::All,
            project: ReadProjectSelector::Current,
            after: None,
            before: None,
            as_of: None,
            include_current_session: true,
            limit: 10,
            cursor: None,
            caller: Some(caller_for(cwd_denied)),
        })
        .await
        .unwrap();
    // 2. Allowed caller targeting disallowed project
    let _ = daemon
        .agent
        .recall(&AgentRecallRequest {
            context: agent_ctx(cwd_allowed),
            queries: vec!["BLOCKED_Q2 sqlite".into()],
            layer: RecallLayer::All,
            project: ReadProjectSelector::Id(p_denied),
            after: None,
            before: None,
            as_of: None,
            include_current_session: true,
            limit: 10,
            cursor: None,
            caller: Some(caller_for(cwd_allowed)),
        })
        .await
        .unwrap();
    // 3. Unknown caller project
    let _ = daemon
        .agent
        .recall(&AgentRecallRequest {
            context: agent_ctx("/work/unknown-cwd"),
            queries: vec!["BLOCKED_Q3 sqlite".into()],
            layer: RecallLayer::All,
            project: ReadProjectSelector::Current,
            after: None,
            before: None,
            as_of: None,
            include_current_session: true,
            limit: 10,
            cursor: None,
            caller: Some(caller_for("/work/unknown-cwd")),
        })
        .await
        .unwrap();
    // 4. Human CLI searching all projects without caller identity
    let _ = daemon
        .human
        .recall(&RecallRequest {
            queries: vec!["BLOCKED_Q4 sqlite".into()],
            layer: RecallLayer::All,
            projects: RecallProjectFilter::All,
            after: None,
            before: None,
            as_of: None,
            include_human_only_states: false,
            exclude_session: None,
            limit: 10,
            cursor: None,
        })
        .await
        .unwrap();
    // 5. Query containing secret (even in allowed project)
    let _ = daemon
        .agent
        .recall(&AgentRecallRequest {
            context: agent_ctx(cwd_allowed),
            queries: vec!["safe".into(), secret_query],
            layer: RecallLayer::All,
            project: ReadProjectSelector::Current,
            after: None,
            before: None,
            as_of: None,
            include_current_session: true,
            limit: 10,
            cursor: None,
            caller: Some(caller_for(cwd_allowed)),
        })
        .await
        .unwrap();

    assert_eq!(
        server.connection_count(),
        conns_frozen,
        "all disallowed/secret queries must make zero TCP connections"
    );
    let after_queries = server.received_string();
    for q in [
        "BLOCKED_Q1",
        "BLOCKED_Q2",
        "BLOCKED_Q3",
        "BLOCKED_Q4",
        "SECRET_QUERY_CANARY",
    ] {
        assert!(!after_queries.contains(q));
    }

    daemon.stop().await;
}

/// Build a long text that splits into >32 segments under `max_tokens = 64` so a single entity
/// requires at least 2 HTTP requests, placing `TAIL_MARKER` strictly in the second request.
fn build_multi_request_body(tail_marker: &str) -> String {
    let mut s = String::new();
    for i in 0..35 {
        let _ = writeln!(
            s,
            "segment_{i:02}_padding_content_for_multi_request_split_block_xxxx"
        );
    }
    s.push_str(tail_marker);
    s
}

#[tokio::test]
async fn interleaved_revoke_archive_purge_and_no_egress_abort_subsequent_requests() {
    #[derive(Clone, Copy)]
    enum InterleaveAction {
        Revoke,
        Archive,
        Purge,
        FlipNoEgress,
    }

    for (idx, action) in [
        InterleaveAction::Revoke,
        InterleaveAction::Archive,
        InterleaveAction::Purge,
        InterleaveAction::FlipNoEgress,
    ]
    .into_iter()
    .enumerate()
    {
        let dir = tempfile::Builder::new()
            .prefix(&format!("sbe4i{idx}"))
            .tempdir_in("/tmp")
            .unwrap();
        let paths = SiltbedPaths::from_root(dir.path().join("s"));
        let clock = Arc::new(AtomicI64::new(1_700_000_000_000));
        let server = FakeEmbedServer::start();
        let spec_id = write_remote_config(&paths, &server.base_url, "embed-v1", 64, None);
        let daemon = RunningDaemon::start(paths.clone(), Arc::clone(&clock)).await;

        let cwd = "/work/interleave";
        let tail_marker = format!("TAIL_NEVER_SENT_CASE_{idx}");
        let body = build_multi_request_body(&tail_marker);
        let mem_id = remember_project_mem(&daemon.agent, cwd, "Long multi-req", &body).await;
        let proj_id = find_project_id_by_cwd(&paths, cwd);

        let (entered_rx, release_tx) = server.arm_pause_next_request();

        // Grant consent -> starts HTTP request #1 (segments 0..32) and pauses inside server!
        daemon
            .human
            .embedding_consent_set(&HumanEmbeddingConsentSetRequest {
                spec_id,
                endpoint: server.base_url.clone(),
                model: "embed-v1".into(),
                project_ids: vec![proj_id.clone()],
                include_events: false,
                expected_revision: None,
            })
            .await
            .unwrap();

        // Wait deterministically for HTTP request #1 to reach the fake server.
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("request 1 arrived at fake server");

        // Perform the interleaving action BEFORE releasing request #1!
        match action {
            InterleaveAction::Revoke => {
                daemon.human.embedding_consent_revoke().await.unwrap();
            }
            InterleaveAction::Archive => {
                let _ = daemon
                    .human
                    .archive(&HumanArchiveRequest {
                        memory_id: mem_id.clone(),
                        expected_version: None,
                        reason: "interleave archive".into(),
                        expected_state: None,
                    })
                    .await
                    .unwrap();
            }
            InterleaveAction::Purge => {
                let target = PurgeTarget::Memory(mem_id.clone());
                let plan_resp = daemon
                    .human
                    .purge_plan(&HumanPurgePlanRequest {
                        target: target.clone(),
                    })
                    .await
                    .unwrap();
                let PurgePlanOutcome::Planned(plan) = plan_resp.outcome else {
                    panic!("expected purge plan");
                };
                let purge_resp = daemon
                    .human
                    .purge(&HumanPurgeRequest {
                        target,
                        plan_token: plan.plan_token,
                    })
                    .await
                    .unwrap();
                assert!(matches!(purge_resp.outcome, PurgeOutcome::Purged(_)));
            }
            InterleaveAction::FlipNoEgress => {
                sqlite3_exec(
                    &paths.store_db(),
                    &format!(
                        "UPDATE projects SET no_egress = 1 WHERE id = '{}';",
                        proj_id.as_str()
                    ),
                );
            }
        }

        // Release request #1 so the worker proceeds to check request #2.
        let _ = release_tx.send(());

        // Wait until worker settles (AwaitingConsent for Revoke, Idle for Archive/Purge/NoEgress).
        let _ = wait_embedding(&daemon.human, |s| match action {
            InterleaveAction::Revoke => s.state == EmbeddingState::AwaitingConsent,
            InterleaveAction::Archive
            | InterleaveAction::Purge
            | InterleaveAction::FlipNoEgress => {
                s.state == EmbeddingState::Idle && s.pending_memories == 0
            }
        })
        .await;

        assert_eq!(
            server.connection_count(),
            1,
            "case {idx}: must NOT send request #2 after interleaving action"
        );
        assert!(
            !server.received_string().contains(&tail_marker),
            "case {idx}: tail segment must never appear in received bytes"
        );
        daemon.stop().await;
    }
}

#[tokio::test]
async fn remote_errors_fallback_cleanly_never_leak_secrets_and_4xx_retries_individually() {
    let dir = tempfile::Builder::new()
        .prefix("sbe4err")
        .tempdir_in("/tmp")
        .unwrap();
    let paths = SiltbedPaths::from_root(dir.path().join("s"));
    let clock = Arc::new(AtomicI64::new(1_700_000_000_000));
    let server = FakeEmbedServer::start();
    let log_start = log_cursor();

    let api_key_val = ["sk-", "demo-key-", "errleaktest9876543210"].concat();
    secrets::write_secret(&paths.secrets_dir(), "api1", &api_key_val).unwrap();
    let spec_id = write_remote_config(&paths, &server.base_url, "embed-err", 2048, Some("api1"));
    let daemon = RunningDaemon::start(paths.clone(), Arc::clone(&clock)).await;

    let cwd = "/work/err-proj";
    let mem_plaintext = "PLAINTEXT_LOG_LEAK_CANARY sqlite wal durability note";
    let _m1 = remember_project_mem(&daemon.agent, cwd, "Wal keyword note", mem_plaintext).await;
    let proj_id = find_project_id_by_cwd(&paths, cwd);

    // 1. Test 400 echoing plaintext + key -> status pauses with `http_rejected`, counters still
    // count the dispatched request/chars (Item 11), and NEVER leaks echo, key, or URL!
    let echo_payload = format!("ECHOED_SECRET_PLAINTEXT_{api_key_val}");
    server.set_behavior(ServerBehavior::Echo400 {
        echo: echo_payload.clone(),
    });
    daemon
        .human
        .embedding_consent_set(&HumanEmbeddingConsentSetRequest {
            spec_id: spec_id.clone(),
            endpoint: server.base_url.clone(),
            model: "embed-err".into(),
            project_ids: vec![proj_id.clone()],
            include_events: false,
            expected_revision: None,
        })
        .await
        .unwrap();
    let st = wait_embedding(&daemon.human, |s| {
        matches!(s.state, EmbeddingState::Paused { .. })
    })
    .await;
    let st_json = serde_json::to_string(&st).unwrap();
    assert!(matches!(
        st.state,
        EmbeddingState::Paused { ref reason, .. } if reason == "http_rejected"
    ));
    let remote_after_400 = st.remote.as_ref().expect("remote status");
    assert!(
        remote_after_400.requests_sent >= 1 && remote_after_400.chars_sent > 0,
        "dispatched failed 400 request must still increment requests_sent and chars_sent"
    );
    assert!(!st_json.contains("ECHOED_SECRET_PLAINTEXT"));
    assert!(!st_json.contains(&api_key_val));
    assert!(!st_json.contains(&server.base_url));
    assert!(!st_json.contains("PLAINTEXT_LOG_LEAK_CANARY"));

    // Recall falls back to keyword results cleanly!
    let query_canary = "QUERY_LOG_LEAK_CANARY";
    let recall_res = daemon
        .agent
        .recall(&AgentRecallRequest {
            context: agent_ctx(cwd),
            queries: vec!["sqlite".into(), query_canary.into()],
            layer: RecallLayer::All,
            project: ReadProjectSelector::Current,
            after: None,
            before: None,
            as_of: None,
            include_current_session: true,
            limit: 10,
            cursor: None,
            caller: Some(caller_for(cwd)),
        })
        .await
        .unwrap();
    assert!(matches!(
        recall_res,
        RecallOutcome::Ok(ref r) if r.semantic == Some(false) && !r.hits.is_empty()
    ));

    // 2. Test Redirect, Oversized, MissingIndex, WrongDims, ZeroVector, RateLimit429!
    for (beh, expected_code) in [
        (ServerBehavior::Redirect, "http_redirect"),
        (ServerBehavior::Oversized, "bad_response"),
        (ServerBehavior::MissingIndex, "bad_response"),
        (ServerBehavior::WrongDims, "bad_response"),
        (ServerBehavior::ZeroVector, "bad_response"),
        (
            ServerBehavior::RateLimit429 {
                retry_after_secs: 180,
                echo: echo_payload.clone(),
            },
            "http_rate_limited",
        ),
    ] {
        server.set_behavior(beh);
        let _ = daemon.human.embedding_reload().await.unwrap();
        let paused = wait_embedding(&daemon.human, |s| {
            matches!(s.state, EmbeddingState::Paused { ref reason, .. } if reason == expected_code)
        })
        .await;
        let json = serde_json::to_string(&paused).unwrap();
        assert!(!json.contains(&api_key_val));
        assert!(!json.contains("ECHOED_SECRET_PLAINTEXT"));
        assert!(!json.contains(&server.base_url));
        if expected_code == "http_rate_limited" {
            let EmbeddingState::Paused { retry_at_ms, .. } = paused.state else {
                panic!("expected paused state on 429");
            };
            let retry_at = retry_at_ms.expect("429 backfill pause MUST populate retry_at_ms");
            assert!(
                retry_at >= clock.load(Ordering::SeqCst) + 180_000,
                "429 Retry-After must pause backfill at least 180s (retry_at={retry_at})"
            );
        }
    }

    // 2b. Verify 429 on the QUERY path also sets `query_state` Paused with `retry_at_ms >= now + 180s`!
    server.set_behavior(ServerBehavior::Ok);
    let _ = daemon.human.embedding_reload().await.unwrap();
    let _ = wait_embedding(&daemon.human, |s| {
        s.state == EmbeddingState::Idle && s.entities_stored == 1
    })
    .await;

    server.set_behavior(ServerBehavior::RateLimit429 {
        retry_after_secs: 180,
        echo: echo_payload,
    });
    let q_429 = daemon
        .agent
        .recall(&AgentRecallRequest {
            context: agent_ctx(cwd),
            queries: vec![query_canary.into()],
            layer: RecallLayer::All,
            project: ReadProjectSelector::Current,
            after: None,
            before: None,
            as_of: None,
            include_current_session: true,
            limit: 10,
            cursor: None,
            caller: Some(caller_for(cwd)),
        })
        .await
        .unwrap();
    assert!(matches!(q_429, RecallOutcome::Ok(ref r) if r.semantic == Some(false)));
    let st_q429 = daemon.human.embedding().await.unwrap();
    match st_q429.query_state {
        Some(EmbeddingQueryState::Paused {
            ref reason,
            retry_at_ms,
        }) => {
            assert_eq!(reason, "http_rate_limited");
            let retry_at = retry_at_ms.expect("429 query pause MUST populate retry_at_ms");
            assert!(
                retry_at >= clock.load(Ordering::SeqCst) + 180_000,
                "429 Retry-After must pause queries at least 180s (retry_at={retry_at})"
            );
        }
        other => panic!("expected query_state Paused(http_rate_limited), got {other:?}"),
    }

    // 3. Slow query (> query_timeout) falls back to keywords cleanly.
    server.set_behavior(ServerBehavior::Ok);
    let _ = daemon.human.embedding_reload().await.unwrap();
    let _ = wait_embedding(&daemon.human, |s| {
        s.state == EmbeddingState::Idle && s.entities_stored == 1
    })
    .await;

    server.set_behavior(ServerBehavior::Slow(Duration::from_millis(700)));
    let slow_recall = daemon
        .agent
        .recall(&AgentRecallRequest {
            context: agent_ctx(cwd),
            queries: vec!["sqlite".into(), query_canary.into()],
            layer: RecallLayer::All,
            project: ReadProjectSelector::Current,
            after: None,
            before: None,
            as_of: None,
            include_current_session: true,
            limit: 10,
            cursor: None,
            caller: Some(caller_for(cwd)),
        })
        .await
        .unwrap();
    assert!(matches!(
        slow_recall,
        RecallOutcome::Ok(ref r) if r.semantic == Some(false) && !r.hits.is_empty()
    ));

    // Verify captured tracing logs contain expected error codes and ZERO leaked secrets,
    // plaintext, response bodies, or full URLs (§4.7)!
    let captured_logs = logs_since(log_start);
    for expected_code in [
        "http_rejected",
        "http_redirect",
        "bad_response",
        "http_rate_limited",
        "query_embed_timeout",
    ] {
        assert!(
            captured_logs.contains(expected_code),
            "expected error code `{expected_code}` in captured tracing logs:\n{captured_logs}"
        );
    }
    for forbidden in [
        "PLAINTEXT_LOG_LEAK_CANARY",
        "QUERY_LOG_LEAK_CANARY",
        "Wal keyword note",
        "ECHOED_SECRET_PLAINTEXT",
        api_key_val.as_str(),
        server.base_url.as_str(),
        "/v1/embeddings",
    ] {
        assert!(
            !captured_logs.contains(forbidden),
            "forbidden value `{forbidden}` leaked into tracing logs:\n{captured_logs}"
        );
    }

    // 4. 4xx `http_rejected` on a multi-item batch retries individually: good entity commits, bad
    // entity fails without globally pausing; when all items in a batch are rejected, it pauses.
    daemon.human.embedding_consent_revoke().await.unwrap();
    let _ = wait_embedding(&daemon.human, |s| {
        s.state == EmbeddingState::AwaitingConsent
    })
    .await;

    server.set_behavior(ServerBehavior::RejectMatchingSubstring {
        needle: "POISON_ENTITY".into(),
    });
    let _m_good =
        remember_project_mem(&daemon.agent, cwd, "Good batch item", "GOOD_BATCH_ITEM").await;
    let _m_bad = remember_project_mem(&daemon.agent, cwd, "Bad batch item", "POISON_ENTITY").await;
    daemon
        .human
        .embedding_consent_set(&HumanEmbeddingConsentSetRequest {
            spec_id,
            endpoint: server.base_url.clone(),
            model: "embed-err".into(),
            project_ids: vec![proj_id],
            include_events: false,
            expected_revision: None,
        })
        .await
        .unwrap();
    let _ = wait_embedding(&daemon.human, |s| {
        s.entities_stored == 2 && s.skipped_entities == 1 && s.state == EmbeddingState::Idle
    })
    .await;

    // 5. All-rejected batch pauses globally with `http_rejected`.
    let _m_bad_only =
        remember_project_mem(&daemon.agent, cwd, "All bad item", "POISON_ENTITY_ALONE").await;
    let _ = wait_embedding(&daemon.human, |s| {
        matches!(s.state, EmbeddingState::Paused { ref reason, .. } if reason == "http_rejected")
    })
    .await;

    daemon.stop().await;
}

#[tokio::test]
async fn secret_file_safety_enforced_with_zero_connections_and_excluded_from_backups() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::Builder::new()
        .prefix("sbe4sec")
        .tempdir_in("/tmp")
        .unwrap();
    let paths = SiltbedPaths::from_root(dir.path().join("s"));
    let clock = Arc::new(AtomicI64::new(1_700_000_000_000));
    let server = FakeEmbedServer::start();

    let spec_id = write_remote_config(&paths, &server.base_url, "embed-sec", 1024, Some("mykey"));
    let daemon = RunningDaemon::start(paths.clone(), Arc::clone(&clock)).await;

    let cwd = "/work/sec-proj";
    let _m1 = remember_project_mem(&daemon.agent, cwd, "Key test", "KEY_TEST_BODY").await;
    let proj_id = find_project_id_by_cwd(&paths, cwd);

    // 1. Missing key file -> `api_key_missing`, ZERO TCP connections.
    daemon
        .human
        .embedding_consent_set(&HumanEmbeddingConsentSetRequest {
            spec_id,
            endpoint: server.base_url.clone(),
            model: "embed-sec".into(),
            project_ids: vec![proj_id],
            include_events: false,
            expected_revision: None,
        })
        .await
        .unwrap();
    let st = wait_embedding(&daemon.human, |s| {
        matches!(s.state, EmbeddingState::Paused { ref reason, .. } if reason == "api_key_missing")
    })
    .await;
    assert_eq!(server.connection_count(), 0);
    // Pre-network rejection (`api_key_missing`) must NOT count as a sent request/chars (Item 11).
    let remote_pre = st.remote.as_ref().expect("remote status");
    assert_eq!(remote_pre.requests_sent, 0);
    assert_eq!(remote_pre.chars_sent, 0);

    // 2. World-readable key file (0644) -> `api_key_missing`, ZERO TCP connections.
    let secret_val = ["sk-", "demo-key-", "backupcheck112233445566"].concat();
    secrets::write_secret(&paths.secrets_dir(), "mykey", &secret_val).unwrap();
    let key_path = paths.secret_file("mykey");
    fs::set_permissions(&key_path, fs::Permissions::from_mode(0o644)).unwrap();
    let _ = daemon.human.embedding_reload().await.unwrap();
    let _ = wait_embedding(&daemon.human, |s| {
        matches!(s.state, EmbeddingState::Paused { ref reason, .. } if reason == "api_key_missing")
    })
    .await;
    assert_eq!(server.connection_count(), 0);

    // 3. Symlink key file -> `api_key_missing`, ZERO TCP connections.
    let outside = dir.path().join("outside_secret");
    fs::write(&outside, &secret_val).unwrap();
    fs::set_permissions(&outside, fs::Permissions::from_mode(0o600)).unwrap();
    fs::remove_file(&key_path).unwrap();
    symlink(&outside, &key_path).unwrap();
    let _ = daemon.human.embedding_reload().await.unwrap();
    let _ = wait_embedding(&daemon.human, |s| {
        matches!(s.state, EmbeddingState::Paused { ref reason, .. } if reason == "api_key_missing")
    })
    .await;
    assert_eq!(server.connection_count(), 0);

    // 4. Replace with valid 0600 regular key file -> succeeds, proves path works!
    fs::remove_file(&key_path).unwrap();
    secrets::write_secret(&paths.secrets_dir(), "mykey", &secret_val).unwrap();
    let _ = daemon.human.embedding_reload().await.unwrap();
    let _ = wait_embedding(&daemon.human, |s| {
        s.state == EmbeddingState::Idle && s.entities_stored == 1
    })
    .await;
    assert!(server.connection_count() >= 1);
    assert!(server.received_string().contains("KEY_TEST_BODY"));

    // 5. Backup file must NEVER contain the API key bytes.
    let backup = daemon
        .human
        .backup(&HumanBackupRequest::default())
        .await
        .unwrap();
    let BackupOutcome::Created(info) = backup.outcome else {
        panic!("expected backup");
    };
    let backup_bytes = fs::read(&info.path).unwrap();
    assert!(
        !backup_bytes
            .windows(secret_val.len())
            .any(|w| w == secret_val.as_bytes()),
        "API key must never appear in backup file"
    );

    // Check daemon status JSON also never contains the API key.
    let daemon_status = daemon.human.status().await.unwrap();
    let status_json = serde_json::to_string(&daemon_status).unwrap();
    assert!(!status_json.contains(&secret_val));

    // Verify `config.toml` backup/test didn't leak key either.
    assert!(
        !fs::read_to_string(paths.config_file())
            .unwrap()
            .contains(&secret_val)
    );
    assert!(Path::new(&key_path).exists());

    daemon.stop().await;
}

#[tokio::test]
async fn caller_identity_and_merged_project_boundaries_block_disallowed_callers_with_zero_connections()
 {
    let dir = tempfile::Builder::new()
        .prefix("sbe4cid")
        .tempdir_in("/tmp")
        .unwrap();
    let paths = SiltbedPaths::from_root(dir.path().join("s"));
    let clock = Arc::new(AtomicI64::new(1_700_000_000_000));
    let server = FakeEmbedServer::start();

    let cwd_a = "/work/proj-alpha";
    let cwd_b = "/work/proj-beta";
    let cwd_old_unlisted = "/work/proj-old-unlisted";
    let cwd_old_no_egress = "/work/proj-old-no-egress";

    let spec_id = write_remote_config(&paths, &server.base_url, "embed-cid", 1024, None);
    let daemon = RunningDaemon::start(paths.clone(), Arc::clone(&clock)).await;

    let _ = remember_project_mem(&daemon.agent, cwd_a, "Alpha note", "ALPHA_WAL_NOTE sqlite").await;
    let _ = remember_project_mem(&daemon.agent, cwd_b, "Beta note", "BETA_NOTE").await;
    let _ = remember_project_mem(&daemon.agent, cwd_old_unlisted, "Old1", "OLD1_NOTE").await;
    let _ = remember_project_mem(&daemon.agent, cwd_old_no_egress, "Old2", "OLD2_NOTE").await;

    let p_a = find_project_id_by_cwd(&paths, cwd_a);
    let p_old_unlisted = find_project_id_by_cwd(&paths, cwd_old_unlisted);
    let p_old_no_egress = find_project_id_by_cwd(&paths, cwd_old_no_egress);

    sqlite3_exec(
        &paths.store_db(),
        &format!(
            "UPDATE projects SET merged_into = '{}' WHERE id = '{}';
             UPDATE projects SET no_egress = 1, merged_into = '{}' WHERE id = '{}';",
            p_a.as_str(),
            p_old_unlisted.as_str(),
            p_a.as_str(),
            p_old_no_egress.as_str(),
        ),
    );

    daemon
        .human
        .embedding_consent_set(&HumanEmbeddingConsentSetRequest {
            spec_id,
            endpoint: server.base_url.clone(),
            model: "embed-cid".into(),
            project_ids: vec![p_a.clone()],
            include_events: false,
            expected_revision: None,
        })
        .await
        .unwrap();
    let _ = wait_embedding(&daemon.human, |s| {
        s.state == EmbeddingState::Idle && s.entities_stored == 1
    })
    .await;

    // Prove the path IS live from allowed directory `cwd_a` (both Agent and Human CLI)!
    let before_live = server.connection_count();
    let ok_agent = daemon
        .agent
        .recall(&AgentRecallRequest {
            context: agent_ctx(cwd_a),
            queries: vec!["sqlite".into()],
            layer: RecallLayer::All,
            project: ReadProjectSelector::Current,
            after: None,
            before: None,
            as_of: None,
            include_current_session: true,
            limit: 10,
            cursor: None,
            caller: Some(caller_for(cwd_a)),
        })
        .await
        .unwrap();
    assert!(matches!(ok_agent, RecallOutcome::Ok(ref r) if r.semantic == Some(true)));
    assert_eq!(server.connection_count(), before_live + 1);

    let ok_human = daemon
        .human
        .recall_with_caller(&HumanRecallRequest::from_recall(
            RecallRequest {
                queries: vec!["sqlite".into()],
                projects: RecallProjectFilter::Only(p_a.clone()),
                ..RecallRequest::default()
            },
            Some(caller_for(cwd_a)),
        ))
        .await
        .unwrap();
    assert!(matches!(ok_human, RecallOutcome::Ok(ref r) if r.semantic == Some(true)));
    assert_eq!(server.connection_count(), before_live + 2);

    // Freeze connection count: every blocked scenario below MUST make ZERO new connections!
    let frozen = server.connection_count();

    // 1. Disallowed dir B passing A's absolute path (MCP `project="/work/proj-alpha"`):
    //    `context` is overridden to A, `caller` carries real dir B -> ZERO connections!
    let r1 = daemon
        .agent
        .recall(&AgentRecallRequest {
            context: agent_ctx(cwd_a),
            queries: vec!["SPOOF_PATH_B_TO_A sqlite".into()],
            layer: RecallLayer::All,
            project: ReadProjectSelector::Current,
            after: None,
            before: None,
            as_of: None,
            include_current_session: true,
            limit: 10,
            cursor: None,
            caller: Some(caller_for(cwd_b)),
        })
        .await
        .unwrap();
    assert!(matches!(r1, RecallOutcome::Ok(ref r) if r.semantic == Some(false)));

    // 2. Disallowed dir B passing A's project ID -> ZERO connections!
    let r2 = daemon
        .agent
        .recall(&AgentRecallRequest {
            context: agent_ctx(cwd_b),
            queries: vec!["SPOOF_ID_B_TO_A sqlite".into()],
            layer: RecallLayer::All,
            project: ReadProjectSelector::Id(p_a.clone()),
            after: None,
            before: None,
            as_of: None,
            include_current_session: true,
            limit: 10,
            cursor: None,
            caller: Some(caller_for(cwd_b)),
        })
        .await
        .unwrap();
    assert!(matches!(r2, RecallOutcome::Ok(ref r) if r.semantic == Some(false)));

    // 3. Disallowed dir B using human CLI `--project A` -> ZERO connections!
    let r3 = daemon
        .human
        .recall_with_caller(&HumanRecallRequest::from_recall(
            RecallRequest {
                queries: vec!["CLI_B_TO_A sqlite".into()],
                projects: RecallProjectFilter::Only(p_a.clone()),
                ..RecallRequest::default()
            },
            Some(caller_for(cwd_b)),
        ))
        .await
        .unwrap();
    assert!(matches!(r3, RecallOutcome::Ok(ref r) if r.semantic == Some(false)));

    // 4. Old directories merged into A (both unlisted and `no_egress=1`) -> ZERO connections!
    for old_dir in [cwd_old_unlisted, cwd_old_no_egress] {
        let r_old_agent = daemon
            .agent
            .recall(&AgentRecallRequest {
                context: agent_ctx(old_dir),
                queries: vec!["OLD_MERGED_AGENT sqlite".into()],
                layer: RecallLayer::All,
                project: ReadProjectSelector::Current,
                after: None,
                before: None,
                as_of: None,
                include_current_session: true,
                limit: 10,
                cursor: None,
                caller: Some(caller_for(old_dir)),
            })
            .await
            .unwrap();
        assert!(matches!(r_old_agent, RecallOutcome::Ok(ref r) if r.semantic == Some(false)));

        let r_old_human = daemon
            .human
            .recall_with_caller(&HumanRecallRequest::from_recall(
                RecallRequest {
                    queries: vec!["OLD_MERGED_HUMAN sqlite".into()],
                    projects: RecallProjectFilter::All,
                    ..RecallRequest::default()
                },
                Some(caller_for(old_dir)),
            ))
            .await
            .unwrap();
        assert!(matches!(r_old_human, RecallOutcome::Ok(ref r) if r.semantic == Some(false)));
    }

    // 5. Missing `caller` field (legacy client) on BOTH Agent and Human routes -> ZERO connections!
    let r_no_caller_agent = daemon
        .agent
        .recall(&AgentRecallRequest {
            context: agent_ctx(cwd_a),
            queries: vec!["LEGACY_AGENT_NO_CALLER sqlite".into()],
            layer: RecallLayer::All,
            project: ReadProjectSelector::Current,
            after: None,
            before: None,
            as_of: None,
            include_current_session: true,
            limit: 10,
            cursor: None,
            caller: None,
        })
        .await
        .unwrap();
    assert!(matches!(r_no_caller_agent, RecallOutcome::Ok(ref r) if r.semantic == Some(false)));

    let r_no_caller_human = daemon
        .human
        .recall(&RecallRequest {
            queries: vec!["LEGACY_HUMAN_NO_CALLER sqlite".into()],
            projects: RecallProjectFilter::Only(p_a),
            ..RecallRequest::default()
        })
        .await
        .unwrap();
    assert!(matches!(r_no_caller_human, RecallOutcome::Ok(ref r) if r.semantic == Some(false)));

    assert_eq!(
        server.connection_count(),
        frozen,
        "all blocked caller / merged / legacy-no-caller queries MUST make zero TCP connections"
    );
    daemon.stop().await;
}

#[tokio::test]
async fn session_from_other_project_is_withheld_and_late_allowed_session_triggers_requeue() {
    let dir = tempfile::Builder::new()
        .prefix("sbe4ses")
        .tempdir_in("/tmp")
        .unwrap();
    let paths = SiltbedPaths::from_root(dir.path().join("s"));
    let clock = Arc::new(AtomicI64::new(1_700_000_000_000));
    let server = FakeEmbedServer::start();

    let cwd_a = "/work/ses-alpha";
    let cwd_b = "/work/ses-beta";

    let (p_a, _p_b) = {
        let mut truth = TruthStore::open_or_init_at(&paths, 1_000).unwrap();
        let EnsureProjectOutcome::Resolved(ra) = truth
            .ensure_project(
                &ProjectIdentity {
                    cwd: Some(cwd_a.into()),
                    ..ProjectIdentity::default()
                },
                1_000,
            )
            .unwrap()
        else {
            panic!("a");
        };
        let EnsureProjectOutcome::Resolved(rb) = truth
            .ensure_project(
                &ProjectIdentity {
                    cwd: Some(cwd_b.into()),
                    ..ProjectIdentity::default()
                },
                1_000,
            )
            .unwrap()
        else {
            panic!("b");
        };
        // Ingest session `sess-b` belonging to project B.
        truth
            .ingest_batch(
                &IngestBatch {
                    provider: "claude_code".into(),
                    locator: "/fake/sb.jsonl".into(),
                    expected_cursor: None,
                    next_cursor: SourceCursor {
                        byte_offset: 10,
                        item: 0,
                    },
                    fingerprint: Some("0123456789abcdef".into()),
                    parser_version: 1,
                    author_rule_version: 1,
                    file: None,
                    reread: false,
                    sessions: vec![SessionInput {
                        native_session_id: "sess-b".into(),
                        project_id: Some(rb.project_id.clone()),
                        parent_native_session_id: None,
                        parent_from_t3: false,
                        title: None,
                        cwd: Some(cwd_b.into()),
                        vendor_meta: None,
                        started_at: Some(2_000),
                        last_event_at: Some(2_000),
                    }],
                    events: vec![NormalizedEvent {
                        provider: "claude_code".into(),
                        native_session_id: "sess-b".into(),
                        dedupe_key: "dk-sb".into(),
                        native_event_id: None,
                        ordinal: 0,
                        role: TranscriptRole::User,
                        author_kind: AuthorKind::Human,
                        author_basis: "test".into(),
                        author_rule_version: 1,
                        origin_kind: OriginKind::Direct,
                        text: "Beta session text".into(),
                        quoted_spans: vec![],
                        t3_quoted_spans: vec![],
                        actions: vec![],
                        vendor_meta: serde_json::json!({}),
                        parser_version: 1,
                        occurred_at: Some(2_000),
                    }],
                    issues: vec![],
                },
                2_000,
            )
            .unwrap();
        (ra.project_id, rb.project_id)
    };

    let spec_id = write_remote_config(&paths, &server.base_url, "embed-ses", 1024, None);
    let daemon = RunningDaemon::start(paths.clone(), Arc::clone(&clock)).await;

    // 1. Write memory into A from B's session (`sess-b`) -> must NEVER leave!
    let mut ctx_from_b = agent_ctx(cwd_a);
    ctx_from_b.native_session_id = Some("sess-b".into());
    let _ = daemon
        .agent
        .remember(&AgentRememberRequest {
            context: ctx_from_b,
            scope: Scope::Project,
            project: BootstrapProjectSelector::Id(p_a.clone()),
            lifecycle: Lifecycle::Durable,
            topic_key: None,
            memory_id: None,
            expected_version: None,
            supersedes_memory_id: None,
            category: Category::Fact,
            stance: Stance::Affirmed,
            title: "Cross-session mem".into(),
            body: "CROSS_SESSION_NEVER_SEND".into(),
            reason: "test".into(),
            quote: None,
            refs: vec![],
            confidence: 1.0,
            valid_from: None,
            valid_to: None,
            expires_at: None,
            idempotency_key: None,
        })
        .await
        .unwrap();

    // 2. Write memory into A from `sess-late-a` BEFORE `sess-late-a` is ingested!
    let mut ctx_late_a = agent_ctx(cwd_a);
    ctx_late_a.native_session_id = Some("sess-late-a".into());
    let _ = daemon
        .agent
        .remember(&AgentRememberRequest {
            context: ctx_late_a,
            scope: Scope::Project,
            project: BootstrapProjectSelector::Current,
            lifecycle: Lifecycle::Durable,
            topic_key: None,
            memory_id: None,
            expected_version: None,
            supersedes_memory_id: None,
            category: Category::Fact,
            stance: Stance::Affirmed,
            title: "Late session mem".into(),
            body: "LATE_SESSION_EVENTUALLY_SENT".into(),
            reason: "test".into(),
            quote: None,
            refs: vec![],
            confidence: 1.0,
            valid_from: None,
            valid_to: None,
            expires_at: None,
            idempotency_key: None,
        })
        .await
        .unwrap();

    // Grant consent for A (memories only). Both memories start withheld (`unapproved`), ZERO connections!
    daemon
        .human
        .embedding_consent_set(&HumanEmbeddingConsentSetRequest {
            spec_id,
            endpoint: server.base_url.clone(),
            model: "embed-ses".into(),
            project_ids: vec![p_a.clone()],
            include_events: false,
            expected_revision: None,
        })
        .await
        .unwrap();
    let st_before = wait_embedding(&daemon.human, |s| {
        s.state == EmbeddingState::Idle && s.pending_memories == 0 && s.pending_events == 0
    })
    .await;
    assert_eq!(st_before.entities_stored, 0);
    assert_eq!(server.connection_count(), 0);
    assert!(
        st_before
            .remote
            .as_ref()
            .is_some_and(|r| r.withheld_unapproved >= 2)
    );

    // Now ingest `sess-late-a` belonging to project A via a real `TruthStore` write + daemon wake!
    // (Using `daemon.stop()` -> ingest -> restart daemon to avoid concurrent SQLite writers, or
    // writing via collector; here restart exercises full catch_up_with_revision cleanly without
    // changing consent_revision!)
    daemon.stop().await;
    {
        let mut truth = TruthStore::open_or_init_at(&paths, 5_000).unwrap();
        truth
            .ingest_batch(
                &IngestBatch {
                    provider: "claude_code".into(),
                    locator: "/fake/sa-late.jsonl".into(),
                    expected_cursor: None,
                    next_cursor: SourceCursor {
                        byte_offset: 10,
                        item: 0,
                    },
                    fingerprint: Some("fedcba9876543210".into()),
                    parser_version: 1,
                    author_rule_version: 1,
                    file: None,
                    reread: false,
                    sessions: vec![SessionInput {
                        native_session_id: "sess-late-a".into(),
                        project_id: Some(p_a),
                        parent_native_session_id: None,
                        parent_from_t3: false,
                        title: None,
                        cwd: Some(cwd_a.into()),
                        vendor_meta: None,
                        started_at: Some(5_000),
                        last_event_at: Some(5_000),
                    }],
                    events: vec![NormalizedEvent {
                        provider: "claude_code".into(),
                        native_session_id: "sess-late-a".into(),
                        dedupe_key: "dk-sa-late".into(),
                        native_event_id: None,
                        ordinal: 0,
                        role: TranscriptRole::User,
                        author_kind: AuthorKind::Human,
                        author_basis: "test".into(),
                        author_rule_version: 1,
                        origin_kind: OriginKind::Direct,
                        text: "Alpha late session message".into(),
                        quoted_spans: vec![],
                        t3_quoted_spans: vec![],
                        actions: vec![],
                        vendor_meta: serde_json::json!({}),
                        parser_version: 1,
                        occurred_at: Some(5_000),
                    }],
                    issues: vec![],
                },
                5_000,
            )
            .unwrap();
    }

    let daemon2 = RunningDaemon::start(paths.clone(), Arc::clone(&clock)).await;
    let st_after = wait_embedding(&daemon2.human, |s| {
        s.state == EmbeddingState::Idle
            && s.entities_stored == 1
            && s.pending_memories == 0
            && s.pending_events == 0
    })
    .await;
    assert_eq!(st_after.entities_stored, 1);
    let received = server.received_string();
    assert!(received.contains("LATE_SESSION_EVENTUALLY_SENT"));
    assert!(!received.contains("CROSS_SESSION_NEVER_SEND"));
    daemon2.stop().await;
}

#[tokio::test]
async fn long_text_with_secret_only_in_second_segment_never_sends_first_segment() {
    let dir = tempfile::Builder::new()
        .prefix("sbe4sg2")
        .tempdir_in("/tmp")
        .unwrap();
    let paths = SiltbedPaths::from_root(dir.path().join("s"));
    let clock = Arc::new(AtomicI64::new(1_700_000_000_000));
    let server = FakeEmbedServer::start();

    // `max_tokens = 64`: construct a contiguous ASCII string with no spaces where bytes 0..64 are
    // `"T\nFIRST_SEG_NEVER_LEAK_"` padded with `'a'` and byte 64 begins with `"ghp_..."`.
    // In the full unsplit text `'a'` immediately precedes `ghp_`, so full-text redaction does NOT
    // fire; once `http.split` cuts at byte 64, segment 2 starts with `ghp_` and hits redaction!
    let title = "T"; // `format_memory_index_text("T", body)` = `"T\n" + body` (2 bytes before body)
    let mut seg1 = "FIRST_SEG_NEVER_LEAK_".to_owned();
    while 2 + seg1.len() < 64 {
        seg1.push('a');
    }
    assert_eq!(2 + seg1.len(), 64);
    let seg2 = ["ghp_", "AbCdEfGhIjKlMnOpQrStUvWxYz0123456789"].concat();
    let body = format!("{seg1}{seg2}");

    let spec_id = write_remote_config(&paths, &server.base_url, "embed-seg2", 64, None);
    let daemon = RunningDaemon::start(paths.clone(), Arc::clone(&clock)).await;

    let cwd = "/work/seg2-proj";
    let _m = remember_project_mem(&daemon.agent, cwd, title, &body).await;
    let proj_id = find_project_id_by_cwd(&paths, cwd);

    daemon
        .human
        .embedding_consent_set(&HumanEmbeddingConsentSetRequest {
            spec_id,
            endpoint: server.base_url.clone(),
            model: "embed-seg2".into(),
            project_ids: vec![proj_id],
            include_events: false,
            expected_revision: None,
        })
        .await
        .unwrap();

    let st = wait_embedding(&daemon.human, |s| {
        s.state == EmbeddingState::Idle
            && s.pending_memories == 0
            && s.remote.as_ref().is_some_and(|r| r.withheld_secret == 1)
    })
    .await;
    assert_eq!(st.entities_stored, 0);
    assert_eq!(
        server.connection_count(),
        0,
        "must make zero TCP connections when segment 2 triggers redaction"
    );
    assert!(
        !server.received_string().contains("FIRST_SEG_NEVER_LEAK"),
        "segment 1 must never appear in received HTTP bytes"
    );

    // Also test >32 segments so segment 1..32 would be in HTTP request #1 and the secret-bearing
    // segment 34 would be in HTTP request #2: `run_remote_batch` MUST check all segments up front
    // so request #1 is never sent either!
    let mut long_prefix = "REQ1_SEG1_NEVER_LEAK_".to_owned();
    while 2 + long_prefix.len() < 33 * 64 {
        long_prefix.push('a');
    }
    assert_eq!(2 + long_prefix.len(), 33 * 64);
    let long_body = format!("{long_prefix}{seg2}");
    let _m_long = remember_project_mem(&daemon.agent, cwd, title, &long_body).await;
    let st2 = wait_embedding(&daemon.human, |s| {
        s.state == EmbeddingState::Idle
            && s.pending_memories == 0
            && s.remote.as_ref().is_some_and(|r| r.withheld_secret == 2)
    })
    .await;
    assert_eq!(st2.entities_stored, 0);
    assert_eq!(
        server.connection_count(),
        0,
        "must make zero TCP connections when segment 34 triggers redaction"
    );
    assert!(
        !server.received_string().contains("REQ1_SEG1_NEVER_LEAK"),
        "request #1 segments must never be sent before checking later segments of the same entity"
    );
    daemon.stop().await;
}

#[tokio::test]
async fn reload_to_off_blocks_new_remote_queries_immediately_while_worker_is_busy() {
    let dir = tempfile::Builder::new()
        .prefix("sbe4rld")
        .tempdir_in("/tmp")
        .unwrap();
    let paths = SiltbedPaths::from_root(dir.path().join("s"));
    let clock = Arc::new(AtomicI64::new(1_700_000_000_000));
    let server = FakeEmbedServer::start();

    let spec_id = write_remote_config(&paths, &server.base_url, "embed-rld", 1024, None);
    let daemon = RunningDaemon::start(paths.clone(), Arc::clone(&clock)).await;

    let cwd = "/work/rld-proj";
    let _m1 = remember_project_mem(&daemon.agent, cwd, "Warmup", "WARMUP_MEM sqlite").await;
    let proj_id = find_project_id_by_cwd(&paths, cwd);

    daemon
        .human
        .embedding_consent_set(&HumanEmbeddingConsentSetRequest {
            spec_id,
            endpoint: server.base_url.clone(),
            model: "embed-rld".into(),
            project_ids: vec![proj_id],
            include_events: false,
            expected_revision: None,
        })
        .await
        .unwrap();
    let _ = wait_embedding(&daemon.human, |s| {
        s.state == EmbeddingState::Idle && s.entities_stored == 1
    })
    .await;

    // Prove query works before `off`.
    let before_q = server.connection_count();
    let ok_q = daemon
        .agent
        .recall(&AgentRecallRequest {
            context: agent_ctx(cwd),
            queries: vec!["sqlite".into()],
            layer: RecallLayer::All,
            project: ReadProjectSelector::Current,
            after: None,
            before: None,
            as_of: None,
            include_current_session: true,
            limit: 10,
            cursor: None,
            caller: Some(caller_for(cwd)),
        })
        .await
        .unwrap();
    assert!(matches!(ok_q, RecallOutcome::Ok(ref r) if r.semantic == Some(true)));
    assert_eq!(server.connection_count(), before_q + 1);

    // Now block the worker inside a backfill HTTP request so `reload()` cannot apply yet!
    let (entered_rx, release_tx) = server.arm_pause_next_request();
    let _m2 = remember_project_mem(&daemon.agent, cwd, "Slow batch", "BLOCK_WORKER_MEM").await;
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("worker entered HTTP request");

    let conns_while_blocked = server.connection_count();

    // Disable embeddings in config.toml and call `embedding_reload()` while worker is STILL stuck!
    fs::write(paths.config_file(), "version = 1\n[retrieval]\n").unwrap();
    let timed_out_reload = daemon.human.embedding_reload().await.unwrap();
    assert_eq!(
        timed_out_reload.reload_applied,
        Some(false),
        "embedding_reload must report reload_applied=Some(false) when worker stays blocked past wait cap"
    );

    // BEFORE releasing the stuck worker request, send a new recall query: it MUST NOT connect!
    let q_after_off = daemon
        .agent
        .recall(&AgentRecallRequest {
            context: agent_ctx(cwd),
            queries: vec!["MUST_NOT_SEND_AFTER_OFF sqlite".into()],
            layer: RecallLayer::All,
            project: ReadProjectSelector::Current,
            after: None,
            before: None,
            as_of: None,
            include_current_session: true,
            limit: 10,
            cursor: None,
            caller: Some(caller_for(cwd)),
        })
        .await
        .unwrap();
    assert!(matches!(
        q_after_off,
        RecallOutcome::Ok(ref r) if r.semantic == Some(false) || r.semantic.is_none()
    ));
    assert_eq!(
        server.connection_count(),
        conns_while_blocked,
        "new remote query MUST NOT connect after reload(off) was requested while worker was busy"
    );
    assert!(!server.received_string().contains("MUST_NOT_SEND_AFTER_OFF"));

    // Release the stuck worker request -> worker applies `Off`, and a subsequent reload confirms
    // `reload_applied == Some(true)` while normal status reads omit `reload_applied`.
    let _ = release_tx.send(());
    let off_st = wait_embedding(&daemon.human, |s| s.state == EmbeddingState::Off).await;
    assert_eq!(off_st.reload_applied, None);
    let confirmed_reload = daemon.human.embedding_reload().await.unwrap();
    assert_eq!(confirmed_reload.reload_applied, Some(true));
    assert_eq!(server.connection_count(), conns_while_blocked);

    daemon.stop().await;
}

#[tokio::test]
async fn single_item_4xx_rejection_skips_after_three_failures_and_unblocks_queue() {
    let dir = tempfile::Builder::new()
        .prefix("sbe4i9")
        .tempdir_in("/tmp")
        .unwrap();
    let paths = SiltbedPaths::from_root(dir.path().join("s"));
    let clock = Arc::new(AtomicI64::new(1_700_000_000_000));
    let server = FakeEmbedServer::start();

    let spec_id = write_remote_config(&paths, &server.base_url, "embed-i9", 2048, None);

    // Short retry backoff so 3 pause-and-retry cycles complete rapidly and deterministically.
    let clock_c = Arc::clone(&clock);
    let cfg = DaemonConfig::new(paths.clone())
        .with_clock(Arc::new(move || clock_c.load(Ordering::SeqCst)))
        .with_vector_min_pending(1)
        .with_vector_max_wait(Duration::from_millis(20))
        .with_vector_remote_rest(Duration::from_millis(5))
        .with_vector_retry_bounds(Duration::from_millis(25), Duration::from_millis(50));
    let bound = BoundDaemon::bind_with_config(cfg).unwrap();
    let (tx, rx) = oneshot::channel();
    let task = tokio::spawn(async move {
        let _ = bound
            .serve_until(async {
                let _ = rx.await;
            })
            .await;
    });
    let human = HumanClient::new(paths.clone());
    let agent = AgentClient::new(paths.clone());
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Ok(st) = human.status().await
            && st.index_ready
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    let cwd = "/work/i9-proj";
    // Make the head memory large (~9000 chars) so `pending_texts` returns it ALONE in a single
    // batch, while a normal memory sits behind it in the queue!
    let poison_body = format!("POISON_HEAD_ONLY {}", "x".repeat(8_500));
    let _m_poison = remember_project_mem(&agent, cwd, "Poison head", &poison_body).await;
    let _m_good = remember_project_mem(&agent, cwd, "Good tail", "GOOD_TAIL_UNBLOCKED").await;
    let proj_id = find_project_id_by_cwd(&paths, cwd);

    server.set_behavior(ServerBehavior::RejectMatchingSubstring {
        needle: "POISON_HEAD_ONLY".into(),
    });

    human
        .embedding_consent_set(&HumanEmbeddingConsentSetRequest {
            spec_id: spec_id.clone(),
            endpoint: server.base_url.clone(),
            model: "embed-i9".into(),
            project_ids: vec![proj_id.clone()],
            include_events: false,
            expected_revision: None,
        })
        .await
        .unwrap();

    // After 3 rejections, `POISON_HEAD_ONLY` is skipped (`skipped_entities == 1`) and
    // `GOOD_TAIL_UNBLOCKED` behind it completes (`entities_stored == 1`, `state == Idle`)!
    let done = wait_embedding(&human, |s| {
        s.state == EmbeddingState::Idle && s.entities_stored == 1 && s.skipped_entities == 1
    })
    .await;
    assert_eq!(done.pending_memories, 0);
    let good_sent_before = server
        .received_string()
        .matches("GOOD_TAIL_UNBLOCKED")
        .count();

    // Part 2: multi-item batch where ALL items are rejected (e.g., provider config error) MUST
    // pause without incrementing `skipped_entities`!
    human.embedding_consent_revoke().await.unwrap();
    let _ = wait_embedding(&human, |s| s.state == EmbeddingState::AwaitingConsent).await;

    server.set_behavior(ServerBehavior::Echo400 {
        echo: "bad model config".into(),
    });
    let _m_all1 = remember_project_mem(&agent, cwd, "All bad 1", "ALL_BAD_ONE").await;
    let _m_all2 = remember_project_mem(&agent, cwd, "All bad 2", "ALL_BAD_TWO").await;

    human
        .embedding_consent_set(&HumanEmbeddingConsentSetRequest {
            spec_id,
            endpoint: server.base_url.clone(),
            model: "embed-i9".into(),
            project_ids: vec![proj_id],
            include_events: false,
            expected_revision: None,
        })
        .await
        .unwrap();

    // The poison head is re-queued by the new consent and skipped again on its own first. Then wait
    // until the two-entity batch has been rejected more often than the 3-failure skip limit: each
    // round sends `ALL_BAD_ONE` twice (once in the group, once alone).
    let deadline = Instant::now() + Duration::from_secs(8);
    while server.received_string().matches("ALL_BAD_ONE").count() < 8 {
        assert!(
            Instant::now() < deadline,
            "the two-entity batch was not retried"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let paused = wait_embedding(&human, |s| {
        matches!(s.state, EmbeddingState::Paused { ref reason, .. } if reason == "http_rejected")
    })
    .await;
    // Only the poison head is skipped. Both entities of the all-rejected batch stay queued, next to
    // the good tail, which the new consent re-queued for checking: its vector is kept, not re-sent.
    assert_eq!(paused.skipped_entities, 1);
    assert_eq!(paused.pending_memories, 3);
    assert_eq!(paused.entities_stored, 1);
    assert_eq!(good_sent_before, 1);
    let good_sent_after = server
        .received_string()
        .matches("GOOD_TAIL_UNBLOCKED")
        .count();
    assert_eq!(good_sent_after, good_sent_before);

    let _ = tx.send(());
    let _ = task.await;
}
