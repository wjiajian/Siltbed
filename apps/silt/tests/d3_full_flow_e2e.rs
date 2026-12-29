#![cfg(unix)]
#![allow(clippy::too_many_lines)]

//! Full end-to-end integration tests for Phase 3 D3 Settings (`docs/PHASE_3_PLAN.md` §17):
//! real `silt` binary + real `BoundDaemon` + real `SiltbedApp` + local mock OpenAI-compatible
//! embedding server, isolated inside a short `/tmp` `SILTBED_HOME`.

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use siltbed_api::agent::AgentClient;
use siltbed_app::{
    AppConfig, DaemonReloadStateView, EmbeddingConfigStateView, EmbeddingConsentPreviewInput,
    EmbeddingWorkerStateView, ExpectedEmbeddingConfigInput, GrantRemoteConsentInput,
    MemoryProjectFilterInput, PresenceCheck, PresenceFuture, PresenceOutcome, RemoteKeyStateView,
    RevokeRemoteConsentInput, SaveRemoteProviderInput, SearchInput, SearchLayerInput, SecretInput,
    SiltbedApp, UnavailableDirectoryPicker, UseRemoteProviderInput,
};
use siltbed_core::api::agent::{AgentContext, AgentRememberRequest};
use siltbed_core::api::human::{HumanApproveRequest, HumanOpenRequest};
use siltbed_core::api::memory::RememberOutcome;
use siltbed_core::api::rpc::{BootstrapProjectSelector, OpenOutcome, OpenTarget};
use siltbed_core::ids::{MemoryId, ProjectId};
use siltbed_core::model::{Category, Lifecycle, Scope, Stance};
use siltbed_core::paths::SiltbedPaths;
use siltbed_daemon::{BoundDaemon, DaemonConfig};
use siltbed_embed::secrets;
use siltbed_human_api::HumanClient;
use tempfile::TempDir;
use tokio::sync::oneshot;

const DIMS: usize = 4;

struct AlwaysVerifiedPresence;

impl PresenceCheck for AlwaysVerifiedPresence {
    fn verify<'a>(&'a self, _reason: &'a str) -> PresenceFuture<'a> {
        Box::pin(async { PresenceOutcome::Verified })
    }
}

fn short_temp_paths(prefix: &str) -> (TempDir, SiltbedPaths) {
    let dir = tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in("/tmp")
        .expect("create short /tmp dir for UDS");
    let root = dir.path().join("s");
    fs::create_dir_all(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    let paths = SiltbedPaths::from_root(root);
    (dir, paths)
}

fn install_real_silt(paths: &SiltbedPaths) {
    let bin_dir = paths.root().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let dest = bin_dir.join("silt");
    let src = env!("CARGO_BIN_EXE_silt");
    if fs::hard_link(src, &dest).is_err() {
        fs::copy(src, &dest).expect("copy real silt binary into SILTBED_HOME/bin/silt");
    }
    fs::set_permissions(&dest, fs::Permissions::from_mode(0o700)).unwrap();
}

struct FakeRemoteEmbedServer {
    base_url: String,
    connections: Arc<AtomicUsize>,
    requests: Arc<AtomicUsize>,
    received_raw: Arc<Mutex<Vec<u8>>>,
    stop: Arc<AtomicBool>,
    addr: SocketAddr,
    thread: Option<thread::JoinHandle<()>>,
}

impl FakeRemoteEmbedServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock remote server");
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();

        let connections = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(AtomicUsize::new(0));
        let received_raw = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));

        let c_conn = Arc::clone(&connections);
        let c_req = Arc::clone(&requests);
        let c_raw = Arc::clone(&received_raw);
        let c_stop = Arc::clone(&stop);

        let thread = thread::spawn(move || {
            while !c_stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        if c_stop.load(Ordering::Acquire) {
                            break;
                        }
                        c_conn.fetch_add(1, Ordering::SeqCst);
                        handle_embed_connection(stream, &c_req, &c_raw);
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
            requests,
            received_raw,
            stop,
            addr,
            thread: Some(thread),
        }
    }

    fn connection_count(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }

    fn request_count(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }

    fn received_text(&self) -> String {
        String::from_utf8_lossy(&self.received_raw.lock().unwrap()).into_owned()
    }
}

impl Drop for FakeRemoteEmbedServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn handle_embed_connection(
    mut stream: TcpStream,
    requests: &Arc<AtomicUsize>,
    received_raw: &Arc<Mutex<Vec<u8>>>,
) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut header_end = None;
    let mut content_len = None;

    loop {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if header_end.is_none()
                    && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    header_end = Some(pos + 4);
                    let hdr = String::from_utf8_lossy(&buf[..pos]);
                    for line in hdr.lines() {
                        if let Some((k, v)) = line.split_once(':')
                            && k.eq_ignore_ascii_case("content-length")
                        {
                            content_len = v.trim().parse::<usize>().ok();
                        }
                    }
                }
                if let Some(hend) = header_end
                    && buf.len() >= hend + content_len.unwrap_or(0)
                {
                    break;
                }
            }
        }
    }

    received_raw.lock().unwrap().extend_from_slice(&buf);
    requests.fetch_add(1, Ordering::SeqCst);

    let body_slice = header_end.map_or(&[][..], |h| &buf[h..]);
    let input_count = serde_json::from_slice::<serde_json::Value>(body_slice)
        .ok()
        .and_then(|v| v.get("input")?.as_array().map(Vec::len))
        .unwrap_or(1)
        .max(1);

    let data: Vec<serde_json::Value> = (0..input_count)
        .map(|i| {
            serde_json::json!({
                "index": i,
                "embedding": [1.0, 0.0, 0.0, 0.0]
            })
        })
        .collect();
    let resp_body = serde_json::json!({ "data": data }).to_string();
    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        resp_body.len(),
        resp_body
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

struct RunningRealDaemon {
    human: HumanClient,
    agent: AgentClient,
    shutdown_tx: Option<oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl RunningRealDaemon {
    async fn start(paths: &SiltbedPaths, home: &std::path::Path) -> Self {
        let cfg = DaemonConfig::new(paths.clone())
            .with_home(Some(home.to_path_buf()))
            .with_vector_min_pending(1)
            .with_vector_max_wait(Duration::from_millis(50))
            .with_vector_remote_rest(Duration::from_millis(10))
            .with_vector_retry_bounds(Duration::from_secs(60), Duration::from_secs(3600))
            .with_vector_query_timeout(Duration::from_millis(500))
            .with_vector_query_retry_bounds(Duration::from_millis(50), Duration::from_millis(200));

        let bound = BoundDaemon::bind_with_config(cfg).expect("bind real daemon");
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

        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            if let Ok(st) = human.status().await
                && st.index_ready
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for real daemon index_ready"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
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
            tokio::time::timeout(Duration::from_secs(8), task)
                .await
                .expect("real daemon must exit promptly on shutdown")
                .expect("daemon task must not panic");
        }
    }
}

impl Drop for RunningRealDaemon {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

async fn seed_approved_memory(
    daemon: &RunningRealDaemon,
    cwd: &str,
    title: &str,
    body: &str,
) -> (ProjectId, MemoryId) {
    let ctx = AgentContext {
        provider: "claude_code".into(),
        native_session_id: None,
        t3_thread_id: None,
        cwd: Some(cwd.into()),
        git_remote: None,
        git_common_dir: None,
        git_branch: None,
    };
    let rem = daemon
        .agent
        .remember(&AgentRememberRequest {
            context: ctx.clone(),
            scope: Scope::Project,
            project: BootstrapProjectSelector::Current,
            lifecycle: Lifecycle::Durable,
            topic_key: None,
            memory_id: None,
            expected_version: None,
            supersedes_memory_id: None,
            category: Category::Decision,
            stance: Stance::Affirmed,
            title: title.into(),
            body: body.into(),
            reason: "e2e seed".into(),
            quote: None,
            refs: Vec::new(),
            confidence: 1.0,
            valid_from: None,
            valid_to: None,
            expires_at: None,
            idempotency_key: None,
        })
        .await
        .expect("seed remember");
    let (memory_id, version_id) = match rem {
        RememberOutcome::Written { state, .. } => (state.memory_id, state.version_id),
        other => panic!("expected Written memory, got {other:?}"),
    };
    let content_hash = match daemon
        .human
        .open(&HumanOpenRequest {
            target: OpenTarget::Memory {
                memory_id: memory_id.clone(),
                version_id: Some(version_id.clone()),
            },
            include_human_only_states: true,
        })
        .await
        .expect("open memory for content_hash")
    {
        OpenOutcome::Memory(detail) => detail.version.content_hash,
        other => panic!("expected OpenOutcome::Memory, got {other:?}"),
    };
    daemon
        .human
        .approve(&HumanApproveRequest {
            memory_id: memory_id.clone(),
            version_id,
            content_hash,
            supersede_decision: None,
            expected_state: None,
            reason: Some("e2e approve".into()),
        })
        .await
        .expect("approve memory");

    let boot = daemon
        .agent
        .bootstrap(&siltbed_core::api::agent::AgentBootstrapRequest {
            project: BootstrapProjectSelector::Current,
            token_budget: None,
            context: ctx,
        })
        .await
        .expect("bootstrap project");
    let project_id = boot.project_id.expect("project_id");
    (project_id, memory_id)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_flow_save_consent_zero_connections_use_requests_revoke_no_new_requests() {
    let (tmp, paths) = short_temp_paths("d3e2ea");
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    install_real_silt(&paths);

    let server = FakeRemoteEmbedServer::start();
    let daemon = RunningRealDaemon::start(&paths, &home).await;
    let app = SiltbedApp::new(
        AppConfig::new(paths.clone(), false),
        Arc::new(AlwaysVerifiedPresence),
        Arc::new(UnavailableDirectoryPicker),
    );

    // Seed one project with an approved memory so the remote worker immediately has eligible work
    // once enabled.
    let (project_id, _) = seed_approved_memory(
        &daemon,
        "/work/d3-e2e-alpha",
        "Alpha Architecture Decision",
        "Use strict local-first storage with explicit egress consent.",
    )
    .await;

    // 1. Save remote provider via `SiltbedApp` -> runs real `silt embedding add --json`.
    let api_key = "sk-e2e-synthetic-flow-a-key";
    let saved = app
        .save_remote_provider(SaveRemoteProviderInput {
            profile: None,
            expected_spec_id: None,
            base_url: server.base_url.clone(),
            model: "embed-e2e-v1".into(),
            dimensions: DIMS,
            min_similarity: 0.5,
            api_key: Some(SecretInput::new(api_key.into())),
        })
        .await
        .expect("save remote provider");
    assert_eq!(saved.profile, "online");
    assert_eq!(saved.key, RemoteKeyStateView::Ready);
    assert!(!saved.in_use);
    assert!(!saved.consented);
    assert_eq!(server.connection_count(), 0);

    // 2. Three-step consent: list projects -> preview -> grant consent.
    let projects = app.embedding_projects().await.expect("embedding_projects");
    assert!(
        projects
            .projects
            .iter()
            .any(|p| p.project_id == project_id.as_str())
    );
    let preview = app
        .embedding_consent_preview(EmbeddingConsentPreviewInput {
            profile: saved.profile.clone(),
            project_ids: vec![project_id.as_str().into()],
            include_events: false,
        })
        .await
        .expect("consent preview");
    assert_eq!(preview.host, "127.0.0.1");
    assert!(preview.stats.memories >= 1);

    let consent_before = app
        .embedding_consent_summary()
        .await
        .expect("consent summary");
    let consent = app
        .grant_remote_consent(GrantRemoteConsentInput {
            profile: saved.profile.clone(),
            expected_spec_id: saved.spec_id.clone(),
            expected_consent_revision: consent_before.consent_revision,
            project_ids: vec![project_id.as_str().into()],
            include_events: false,
            typed_host: "127.0.0.1".into(),
        })
        .await
        .expect("grant remote consent");
    assert_eq!(consent.matched_profile.as_deref(), Some("online"));
    assert_eq!(consent.allowed_project_count, 1);

    // Zero connections before explicit `use_remote_provider`!
    assert_eq!(
        app.embedding_status().await.unwrap().state,
        EmbeddingWorkerStateView::Off
    );
    assert_eq!(
        server.connection_count(),
        0,
        "saving and granting consent must produce zero connections to remote server"
    );

    // 3. Switch to online provider via `use_remote_provider` -> real `silt embedding use --json`.
    let catalog = app.embedding_catalog().await.expect("embedding catalog");
    assert_eq!(catalog.config.state, EmbeddingConfigStateView::Off);
    let use_res = app
        .use_remote_provider(UseRemoteProviderInput {
            profile: saved.profile.clone(),
            expected_spec_id: saved.spec_id.clone(),
            expected_consent_revision: consent.revision,
            expected_config: ExpectedEmbeddingConfigInput {
                state: catalog.config.state,
                active_profile: catalog.config.active_profile.clone(),
                active_model: catalog.config.active_model.clone(),
            },
        })
        .await
        .expect("use remote provider");
    assert_eq!(use_res.daemon, DaemonReloadStateView::Reloaded);

    // Wait on real condition: fake server receives at least 1 request and daemon finishes embedding.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let st = app.embedding_status().await.expect("embedding_status");
        if server.request_count() >= 1 && st.vectors_stored >= 1 && st.pending_memories == 0 {
            assert_eq!(
                st.remote.as_ref().and_then(|r| r.spec_id.as_deref()),
                Some(saved.spec_id.as_str()),
                "daemon must report the loaded remote spec_id in EmbeddingRemoteStatus"
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for remote embedding request; reqs={}, status={st:?}",
            server.request_count()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let received = server.received_text();
    assert!(
        received.contains(&format!("Bearer {api_key}"))
            || received.to_ascii_lowercase().contains(&format!(
                "authorization: bearer {}",
                api_key.to_ascii_lowercase()
            )),
        "remote server must receive the stored API key in Authorization header"
    );
    assert!(
        received.contains("Alpha Architecture Decision"),
        "remote server must receive approved memory content"
    );

    // 4. Revoke consent -> turns off config & daemon, and NO new requests ever arrive afterwards!
    let rev = app
        .revoke_remote_consent(RevokeRemoteConsentInput {
            expected_consent_revision: None,
        })
        .await
        .expect("revoke remote consent");
    assert!(rev.revoked);
    assert!(rev.turned_off);
    assert_eq!(rev.daemon, Some(DaemonReloadStateView::Reloaded));
    assert!(rev.off_error.is_none());

    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let st = app.embedding_status().await.expect("embedding_status");
        if st.state == EmbeddingWorkerStateView::Off {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for embedding worker Off after revoke; last={st:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        app.embedding_consent_summary()
            .await
            .expect("consent summary after revoke")
            .consent
            .is_none()
    );

    let conns_after_revoke = server.connection_count();
    let reqs_after_revoke = server.request_count();

    // Seed & approve a second memory and run search so the daemon actively processes new content.
    let _ = seed_approved_memory(
        &daemon,
        "/work/d3-e2e-alpha",
        "Post-Revoke Private Note",
        "UniqueKeywordAfterRevoke must never leave local machine.",
    )
    .await;

    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let sr = app
            .search(SearchInput {
                query: "UniqueKeywordAfterRevoke".into(),
                layer: SearchLayerInput::Memories,
                project: MemoryProjectFilterInput::Project(project_id.as_str().into()),
                after: None,
                before: None,
                include_human_only_states: false,
                cursor: None,
            })
            .await
            .expect("search post-revoke memory");
        if !sr.hits.is_empty() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for keyword index of post-revoke memory"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    assert_eq!(
        app.embedding_status().await.unwrap().state,
        EmbeddingWorkerStateView::Off
    );
    assert_eq!(
        server.connection_count(),
        conns_after_revoke,
        "no new TCP connections may occur after revoke"
    );
    assert_eq!(
        server.request_count(),
        reqs_after_revoke,
        "no new HTTP requests may occur after revoke"
    );

    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_flow_preselected_without_consent_three_step_consent_turns_off_zero_connections_then_use()
 {
    let (tmp, paths) = short_temp_paths("d3e2eb");
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    install_real_silt(&paths);

    let server = FakeRemoteEmbedServer::start();

    // Pre-write `config.toml` selecting `[embedding.online]` + secret WITHOUT any DB consent.
    secrets::write_secret(&paths.secrets_dir(), "online", "sk-e2e-preselected-key").unwrap();
    let cfg_text = format!(
        "version = 1\n\n[retrieval]\nembedding = \"online\"\n\n[embedding.online]\nkind = \"openai-compatible\"\nbase_url = \"{}\"\nmodel = \"embed-preselected-v1\"\ndimensions = {DIMS}\nmin_similarity = 0.5\napi_key = \"file:online\"\n",
        server.base_url
    );
    fs::write(paths.config_file(), &cfg_text).unwrap();
    fs::set_permissions(paths.config_file(), fs::Permissions::from_mode(0o600)).unwrap();

    let daemon = RunningRealDaemon::start(&paths, &home).await;
    let app = SiltbedApp::new(
        AppConfig::new(paths.clone(), false),
        Arc::new(AlwaysVerifiedPresence),
        Arc::new(UnavailableDirectoryPicker),
    );

    let (project_id, _) = seed_approved_memory(
        &daemon,
        "/work/d3-e2e-beta",
        "Beta Preselected Memory",
        "UniquePreselectedToken must stay local until explicit use.",
    )
    .await;

    // Wait on real condition: daemon observes the pre-selected unconsented remote config and
    // enters `AwaitingConsent` with zero network connections.
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let st = app.embedding_status().await.expect("embedding_status");
        if st.state == EmbeddingWorkerStateView::AwaitingConsent {
            assert_eq!(
                st.remote.as_ref().and_then(|r| r.spec_id.as_deref()),
                Some(
                    app.embedding_catalog().await.unwrap().remotes[0]
                        .spec_id
                        .as_str()
                ),
                "daemon must report spec_id even while AwaitingConsent"
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for AwaitingConsent; last={st:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(server.connection_count(), 0);

    // Three-step consent flow on the pre-selected profile.
    let catalog_before = app.embedding_catalog().await.expect("catalog before");
    assert_eq!(
        catalog_before.config.state,
        EmbeddingConfigStateView::Remote
    );
    assert_eq!(
        catalog_before.config.active_profile.as_deref(),
        Some("online")
    );
    let remote = catalog_before
        .remotes
        .iter()
        .find(|r| r.profile == "online")
        .expect("online profile");
    assert!(remote.in_use);

    let projects = app.embedding_projects().await.expect("embedding_projects");
    assert!(
        projects
            .projects
            .iter()
            .any(|p| p.project_id == project_id.as_str())
    );
    let preview = app
        .embedding_consent_preview(EmbeddingConsentPreviewInput {
            profile: "online".into(),
            project_ids: vec![project_id.as_str().into()],
            include_events: false,
        })
        .await
        .expect("consent preview");
    assert_eq!(preview.host, "127.0.0.1");

    let consent_before = app
        .embedding_consent_summary()
        .await
        .expect("consent summary");
    let consent = app
        .grant_remote_consent(GrantRemoteConsentInput {
            profile: "online".into(),
            expected_spec_id: remote.spec_id.clone(),
            expected_consent_revision: consent_before.consent_revision,
            project_ids: vec![project_id.as_str().into()],
            include_events: false,
            typed_host: "127.0.0.1".into(),
        })
        .await
        .expect("grant remote consent");

    // Consent != enabling: config MUST now be turned `off`, daemon MUST be `Off`, and ZERO
    // connections may have been made!
    let catalog_after_consent = app
        .embedding_catalog()
        .await
        .expect("catalog after consent");
    assert_eq!(
        catalog_after_consent.config.state,
        EmbeddingConfigStateView::Off,
        "granting consent on a pre-selected profile must turn config off first"
    );
    assert_eq!(catalog_after_consent.config.active_profile, None);
    assert!(
        !catalog_after_consent.remotes[0].in_use,
        "remote profile must no longer be in_use after consent"
    );
    assert!(catalog_after_consent.remotes[0].consented);
    assert_eq!(
        app.embedding_status().await.unwrap().state,
        EmbeddingWorkerStateView::Off
    );

    // Seed another approved memory and search for it to ensure daemon runs a full cycle while
    // still producing ZERO connections!
    let _ = seed_approved_memory(
        &daemon,
        "/work/d3-e2e-beta",
        "Beta Second Memory Before Use",
        "UniqueBeforeUseToken must also stay local until explicit use.",
    )
    .await;
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let sr = app
            .search(SearchInput {
                query: "UniqueBeforeUseToken".into(),
                layer: SearchLayerInput::Memories,
                project: MemoryProjectFilterInput::Project(project_id.as_str().into()),
                after: None,
                before: None,
                include_human_only_states: false,
                cursor: None,
            })
            .await
            .expect("search before use");
        if !sr.hits.is_empty() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for keyword index of second memory"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        server.connection_count(),
        0,
        "must still have ZERO connections after consent on pre-selected profile"
    );
    assert_eq!(server.request_count(), 0);

    // Now explicitly switch to the online provider -> requests MUST arrive!
    let use_res = app
        .use_remote_provider(UseRemoteProviderInput {
            profile: "online".into(),
            expected_spec_id: remote.spec_id.clone(),
            expected_consent_revision: consent.revision,
            expected_config: ExpectedEmbeddingConfigInput {
                state: catalog_after_consent.config.state,
                active_profile: catalog_after_consent.config.active_profile.clone(),
                active_model: catalog_after_consent.config.active_model.clone(),
            },
        })
        .await
        .expect("use remote provider");
    assert_eq!(use_res.daemon, DaemonReloadStateView::Reloaded);

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let st = app.embedding_status().await.expect("embedding_status");
        if server.request_count() >= 1 && st.vectors_stored >= 2 && st.pending_memories == 0 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for remote embedding requests after explicit use; reqs={}, status={st:?}",
            server.request_count()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(server.received_text().contains("Beta Preselected Memory"));

    daemon.stop().await;
}
