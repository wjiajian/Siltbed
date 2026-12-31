#![cfg(unix)]
#![allow(clippy::too_many_lines)]

//! Daemon RPC integration tests for Phase 3 D3 additions (`docs/PHASE_3_PLAN.md` §17.3, §17.6):
//! - `POST /v1/human/embedding_projects` via `HumanClient` under `HumanOnly` access mode +
//!   round-tripping its returned project IDs into `POST /v1/human/embedding_consent_set`.
//! - `POST /v1/human/source_set` granular HTTP 400 `source_dir_*` error codes with unchanged
//!   messages.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use siltbed_adapters::VendorHomes;
use siltbed_core::api::human::{
    HumanAccessSetRequest, HumanEmbeddingConsentSetRequest, HumanSourceSetRequest, SourceSetAction,
};
use siltbed_core::model::{Category, Lifecycle, Scope, Stance};
use siltbed_core::paths::SiltbedPaths;
use siltbed_core::trust::WriteActor;
use siltbed_daemon::{BoundDaemon, DaemonConfig};
use siltbed_human_api::HumanClient;
use siltbed_rpc::{ApiError, routes::error_codes};
use siltbed_store::{EnsureProjectOutcome, ProjectIdentity, RememberRequest, TruthStore};
use tokio::sync::oneshot;

struct TestDaemon {
    tmp: tempfile::TempDir,
    home: PathBuf,
    paths: SiltbedPaths,
    codex_dir: PathBuf,
    shutdown: Option<oneshot::Sender<()>>,
    server: Option<tokio::task::JoinHandle<()>>,
}

impl TestDaemon {
    fn start(prefix: &str) -> Self {
        let tmp = tempfile::Builder::new()
            .prefix(prefix)
            .tempdir_in("/tmp")
            .expect("create short /tmp dir");
        let home = tmp.path().join("u");
        let root = tmp.path().join("s");
        let claude_dir = home.join(".claude");
        let codex_dir = home.join(".codex");
        let gemini_dir = home.join(".gemini");
        fs::create_dir_all(&claude_dir).unwrap();
        fs::create_dir_all(&codex_dir).unwrap();
        fs::create_dir_all(&gemini_dir).unwrap();

        let paths = SiltbedPaths::from_root(root);
        let clock_ms = Arc::new(AtomicI64::new(1_700_000_000_000));
        let clock_ref = Arc::clone(&clock_ms);
        let config = DaemonConfig::new(paths.clone())
            .with_home(Some(home.clone()))
            .with_homes(VendorHomes {
                claude: Some(claude_dir),
                codex: Some(codex_dir.clone()),
                gemini: Some(gemini_dir),
                t3: None,
            })
            .with_clock(Arc::new(move || clock_ref.load(Ordering::SeqCst)));

        let bound = BoundDaemon::bind_with_config(config).unwrap();
        let (tx, rx) = oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let _ = bound
                .serve_until(async {
                    let _ = rx.await;
                })
                .await;
        });

        Self {
            tmp,
            home,
            paths,
            codex_dir,
            shutdown: Some(tx),
            server: Some(server),
        }
    }

    fn human(&self) -> HumanClient {
        HumanClient::new(self.paths.clone())
    }

    async fn stop(mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        if let Some(h) = self.server.take() {
            let _ = h.await;
        }
    }
}

#[tokio::test]
async fn embedding_projects_rpc_works_under_human_only_and_feeds_consent_set() {
    let tmp = tempfile::Builder::new()
        .prefix("sbd3rpc")
        .tempdir_in("/tmp")
        .unwrap();
    let home = tmp.path().join("u");
    let root = tmp.path().join("s");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&root).unwrap();
    let paths = SiltbedPaths::from_root(root);

    // Seed two projects and one active memory using TruthStore's public API.
    let pid_alpha = {
        let mut store = TruthStore::open(&paths.store_db()).unwrap();
        let EnsureProjectOutcome::Resolved(rep) = store
            .ensure_project(
                &ProjectIdentity {
                    name: Some("Alpha".into()),
                    cwd: Some("/work/alpha".into()),
                    ..Default::default()
                },
                1_700_000_000_000,
            )
            .unwrap()
        else {
            panic!("expected project resolved");
        };
        let _ = store
            .ensure_project(
                &ProjectIdentity {
                    name: Some("Beta".into()),
                    cwd: Some("/work/beta".into()),
                    ..Default::default()
                },
                1_700_000_000_001,
            )
            .unwrap();
        store
            .remember(
                &RememberRequest {
                    memory_id: None,
                    expected_version: None,
                    actor: WriteActor::Human,
                    scope: Scope::Project,
                    project_id: Some(rep.project_id.clone()),
                    origin_project_id: Some(rep.project_id.clone()),
                    lifecycle: Lifecycle::Durable,
                    category: Category::Fact,
                    stance: Stance::Affirmed,
                    topic_key: None,
                    title: "Alpha fact".into(),
                    body: "Synthetic fact body".into(),
                    reason: "seed".into(),
                    quote: None,
                    unverified_quote: None,
                    provider: None,
                    native_session_id: None,
                    git_branch: None,
                    refs: Vec::new(),
                    supersedes_memory_id: None,
                    supersede_decision: None,
                    valid_from: None,
                    valid_to: None,
                    expires_at: None,
                    confidence: 1.0,
                    idempotency_key: None,
                    allow_global_policy_override: false,
                },
                1_700_000_000_002,
            )
            .unwrap();
        rep.project_id
    };

    let config = DaemonConfig::new(paths.clone()).with_home(Some(home));
    let bound = BoundDaemon::bind_with_config(config).unwrap();
    let (tx, rx) = oneshot::channel::<()>();
    let srv = tokio::spawn(async move {
        let _ = bound
            .serve_until(async {
                let _ = rx.await;
            })
            .await;
    });

    let human = HumanClient::new(paths);
    human
        .access_set(&HumanAccessSetRequest {
            agent_mode: Some(siltbed_core::model::AgentAccessMode::HumanOnly),
            require_terminal: None,
        })
        .await
        .unwrap();

    let resp = human.embedding_projects().await.unwrap();
    assert_eq!(resp.projects.len(), 2);
    assert_eq!(resp.projects[0].name, "Alpha");
    assert_eq!(resp.projects[0].project_id, pid_alpha);
    assert_eq!(resp.projects[0].memories, 1);
    assert_eq!(resp.projects[0].blocked, None);
    assert_eq!(resp.projects[1].name, "Beta");
    assert_eq!(resp.projects[1].memories, 0);

    let consent = human
        .embedding_consent_set(&HumanEmbeddingConsentSetRequest {
            spec_id: "c".repeat(64),
            endpoint: "https://api.example.com/v1".into(),
            model: "embed-v1".into(),
            project_ids: vec![pid_alpha.clone()],
            include_events: false,
            expected_revision: None,
        })
        .await
        .unwrap();
    assert_eq!(consent.allowed_projects, vec![pid_alpha]);

    let _ = tx.send(());
    let _ = srv.await;
}

#[tokio::test]
async fn source_set_returns_granular_error_codes_with_http_400() {
    let d = TestDaemon::start("sbd3src");
    let human = d.human();

    let assert_code = |res: Result<_, ApiError>, expected_code: &str| match res {
        Err(ApiError::Remote { status, code, .. }) => {
            assert_eq!(
                status.as_u16(),
                400,
                "expected HTTP 400 for {expected_code}"
            );
            assert_eq!(
                code, expected_code,
                "expected error code {expected_code}, got {code}"
            );
        }
        other => panic!("expected Remote 400 {expected_code}, got {other:?}"),
    };

    let set_dir = |provider: &str, dir: &str| {
        let client = human.clone();
        let p = provider.to_owned();
        let dir = dir.to_owned();
        async move {
            client
                .source_set(&HumanSourceSetRequest {
                    provider: p,
                    action: SourceSetAction::SetDir,
                    root_dir: Some(dir),
                })
                .await
        }
    };

    // 1. `source_dir_invalid`: empty string and NUL byte.
    assert_code(
        set_dir("claude_code", "").await,
        error_codes::SOURCE_DIR_INVALID,
    );
    assert_code(
        set_dir("claude_code", "/tmp/bad\0dir").await,
        error_codes::SOURCE_DIR_INVALID,
    );

    // 2. `source_dir_not_absolute`: relative path.
    assert_code(
        set_dir("claude_code", "relative/path").await,
        error_codes::SOURCE_DIR_NOT_ABSOLUTE,
    );

    // 3. `source_dir_not_found`: non-existent path and regular file.
    let missing = d.tmp.path().join("does_not_exist");
    assert_code(
        set_dir("claude_code", missing.to_str().unwrap()).await,
        error_codes::SOURCE_DIR_NOT_FOUND,
    );
    let file_path = d.tmp.path().join("not_a_dir");
    fs::write(&file_path, b"hi").unwrap();
    assert_code(
        set_dir("claude_code", file_path.to_str().unwrap()).await,
        error_codes::SOURCE_DIR_NOT_FOUND,
    );

    // 4. `source_dir_unreadable`: chmod 000 directory.
    let unreadable = d.tmp.path().join("unreadable");
    fs::create_dir_all(&unreadable).unwrap();
    fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000)).unwrap();
    assert_code(
        set_dir("claude_code", unreadable.to_str().unwrap()).await,
        error_codes::SOURCE_DIR_UNREADABLE,
    );
    fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o700)).unwrap();

    // 5. `source_dir_too_broad`: `/`, user home, SILTBED_HOME, ancestor & descendant of SILTBED_HOME.
    assert_code(
        set_dir("claude_code", "/").await,
        error_codes::SOURCE_DIR_TOO_BROAD,
    );
    assert_code(
        set_dir("claude_code", d.home.to_str().unwrap()).await,
        error_codes::SOURCE_DIR_TOO_BROAD,
    );
    assert_code(
        set_dir("claude_code", d.paths.root().to_str().unwrap()).await,
        error_codes::SOURCE_DIR_TOO_BROAD,
    );
    assert_code(
        set_dir("claude_code", d.tmp.path().to_str().unwrap()).await,
        error_codes::SOURCE_DIR_TOO_BROAD,
    );
    let inside_siltbed = d.paths.root().join("sub");
    fs::create_dir_all(&inside_siltbed).unwrap();
    assert_code(
        set_dir("claude_code", inside_siltbed.to_str().unwrap()).await,
        error_codes::SOURCE_DIR_TOO_BROAD,
    );

    // 6. `source_dir_overlap`: matching/containing/contained-in another source's directory.
    assert_code(
        set_dir("claude_code", d.codex_dir.to_str().unwrap()).await,
        error_codes::SOURCE_DIR_OVERLAP,
    );
    let codex_child = d.codex_dir.join("sub");
    fs::create_dir_all(&codex_child).unwrap();
    assert_code(
        set_dir("claude_code", codex_child.to_str().unwrap()).await,
        error_codes::SOURCE_DIR_OVERLAP,
    );

    d.stop().await;
}
