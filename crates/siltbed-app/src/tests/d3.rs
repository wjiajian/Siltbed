#![cfg(unix)]
#![allow(clippy::too_many_lines)]

//! Comprehensive tests for Phase 3 D3 Settings logic in `siltbed-app`
//! (`docs/PHASE_3_PLAN.md` §17.4, §17.6).

use std::collections::VecDeque;
use std::fs;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use siltbed_core::api::human::{
    AccessPolicy, EmbeddingConsent, EmbeddingConsentState, EmbeddingRemoteStatus, EmbeddingState,
    EmbeddingStatus, HumanEmbeddingConsentResponse, HumanEmbeddingProjectsResponse,
    HumanSourcesResponse, SourceStatusItem,
};
use siltbed_core::api::rpc::{HelloResponse, RPC_VERSION};
use siltbed_core::ids::ProjectId;
use siltbed_core::model::AgentAccessMode;
use siltbed_core::paths::SiltbedPaths;
use siltbed_daemon::{BoundDaemon, DaemonConfig};
use siltbed_human_api::HumanClient;
use tokio::sync::oneshot;

use crate::d3_types::{
    BuiltinModelFileStateView, DaemonReloadStateView, DirectoryPickFuture, DirectoryPickOutcome,
    DirectoryPicker, DisableEmbeddingInput, EmbeddingConfigStateView, EmbeddingConsentPreviewInput,
    ExpectedAccessPolicyInput, ExpectedEmbeddingConfigInput, ExpectedSourceStateInput,
    GrantRemoteConsentInput, ModelDownloadStatusView, ResetSourceDirInput,
    RevokeRemoteConsentInput, SaveRemoteProviderInput, SecretInput, SetAccessPolicyInput,
    SetSourceDirInput, SetSourceDirOutcomeView, SetSourceEnabledInput, StartModelDownloadInput,
    UseBuiltinModelInput, UseRemoteProviderInput,
};
use crate::error::AppErrorKind;
use crate::gate::{PRESENCE_WINDOW_MS, PresenceCheck, PresenceOutcome, WallClock};
use crate::tests::{BlockingPresence, MockClock, ScriptedPresence, short_temp_paths};
use crate::types::AgentAccessModeView;
use crate::{AppConfig, SiltbedApp};

struct ScriptedPicker {
    outcomes: Mutex<VecDeque<DirectoryPickOutcome>>,
    initial_dirs: Mutex<Vec<Option<PathBuf>>>,
}

impl ScriptedPicker {
    fn new(outcomes: impl IntoIterator<Item = DirectoryPickOutcome>) -> Self {
        Self {
            outcomes: Mutex::new(outcomes.into_iter().collect()),
            initial_dirs: Mutex::new(Vec::new()),
        }
    }

    fn initial_dirs(&self) -> Vec<Option<PathBuf>> {
        self.initial_dirs.lock().unwrap().clone()
    }
}

impl DirectoryPicker for ScriptedPicker {
    fn pick_directory<'a>(&'a self, initial_dir: Option<&'a Path>) -> DirectoryPickFuture<'a> {
        self.initial_dirs
            .lock()
            .unwrap()
            .push(initial_dir.map(Path::to_path_buf));
        let next = self
            .outcomes
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(DirectoryPickOutcome::Cancelled);
        Box::pin(async move { next })
    }
}

fn install_fake_silt(paths: &SiltbedPaths, script: &str) -> PathBuf {
    let bin_dir = paths.root().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let bin = bin_dir.join("silt");
    fs::write(&bin, script).unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).unwrap();
    bin
}

fn read_lines(path: &Path) -> Vec<String> {
    match fs::read_to_string(path) {
        Ok(s) => s
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(str::to_owned)
            .collect(),
        Err(_) => Vec::new(),
    }
}

fn is_pid_alive(pid: i32) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .status()
        .is_ok_and(|s| s.success())
}

struct MockDaemonState {
    access: Mutex<AccessPolicy>,
    sources: Mutex<Vec<SourceStatusItem>>,
    embedding: Mutex<Option<EmbeddingStatus>>,
    consent: Mutex<Option<EmbeddingConsent>>,
    consent_revision: Mutex<i64>,
    access_set_calls: AtomicUsize,
    access_set_requests: Mutex<Vec<siltbed_core::api::human::HumanAccessSetRequest>>,
    source_set_calls: AtomicUsize,
    consent_set_calls: AtomicUsize,
    consent_revoke_calls: AtomicUsize,
    reload_calls: AtomicUsize,
}

impl MockDaemonState {
    fn new(default_dir: &Path) -> Arc<Self> {
        Arc::new(Self {
            access: Mutex::new(AccessPolicy {
                agent_mode: AgentAccessMode::WriteOnly,
                require_terminal: false,
                updated_at: 1,
            }),
            sources: Mutex::new(vec![SourceStatusItem {
                provider: "claude_code".into(),
                display_name: "Claude Code".into(),
                enabled: true,
                root_dir: Some(default_dir.display().to_string()),
                is_default_dir: true,
                dir_exists: true,
                sessions: 3,
                events: 10,
                last_ok_at: Some(1_700_000_000_000),
                error_count: 0,
                updated_at: 1,
            }]),
            embedding: Mutex::new(Some(EmbeddingStatus::off())),
            consent: Mutex::new(None),
            consent_revision: Mutex::new(1),
            access_set_calls: AtomicUsize::new(0),
            access_set_requests: Mutex::new(Vec::new()),
            source_set_calls: AtomicUsize::new(0),
            consent_set_calls: AtomicUsize::new(0),
            consent_revoke_calls: AtomicUsize::new(0),
            reload_calls: AtomicUsize::new(0),
        })
    }
}

fn spawn_mock_daemon(
    paths: &SiltbedPaths,
    st: &Arc<MockDaemonState>,
) -> (oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
    fs::create_dir_all(paths.run_dir()).unwrap();
    let sock = paths.validated_daemon_socket().unwrap();
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();

    let s_acc = Arc::clone(st);
    let s_acc_set = Arc::clone(st);
    let s_src = Arc::clone(st);
    let s_src_set = Arc::clone(st);
    let s_emb = Arc::clone(st);
    let s_reload = Arc::clone(st);
    let s_con = Arc::clone(st);
    let s_con_set = Arc::clone(st);
    let s_con_rev = Arc::clone(st);

    let router = Router::new()
        .route(
            "/v1/hello",
            get(|| async {
                Json(HelloResponse {
                    service: "siltbed-memoryd".into(),
                    version: env!("CARGO_PKG_VERSION").into(),
                    rpc_version: RPC_VERSION,
                    store_schema_version: 5,
                    sqlite_version: "3.51.3".into(),
                    pid: std::process::id(),
                })
            }),
        )
        .route(
            "/v1/human/access",
            post(move || {
                let s = Arc::clone(&s_acc);
                async move { Json(*s.access.lock().unwrap()) }
            }),
        )
        .route(
            "/v1/human/access_set",
            post(
                move |Json(req): Json<siltbed_core::api::human::HumanAccessSetRequest>| {
                    let s = Arc::clone(&s_acc_set);
                    async move {
                        s.access_set_calls.fetch_add(1, Ordering::SeqCst);
                        s.access_set_requests.lock().unwrap().push(req);
                        let mut guard = s.access.lock().unwrap();
                        if let Some(m) = req.agent_mode {
                            guard.agent_mode = m;
                        }
                        if let Some(rt) = req.require_terminal {
                            guard.require_terminal = rt;
                        }
                        guard.updated_at += 1;
                        Json(*guard)
                    }
                },
            ),
        )
        .route(
            "/v1/human/sources",
            post(move || {
                let s = Arc::clone(&s_src);
                async move {
                    Json(HumanSourcesResponse {
                        sources: s.sources.lock().unwrap().clone(),
                    })
                }
            }),
        )
        .route(
            "/v1/human/source_set",
            post(
                move |Json(req): Json<siltbed_core::api::human::HumanSourceSetRequest>| {
                    let s = Arc::clone(&s_src_set);
                    async move {
                        s.source_set_calls.fetch_add(1, Ordering::SeqCst);
                        let mut guard = s.sources.lock().unwrap();
                        let item = guard
                            .iter_mut()
                            .find(|x| x.provider == req.provider)
                            .expect("provider");
                        match req.action {
                            siltbed_core::api::human::SourceSetAction::Enable => {
                                item.enabled = true;
                            }
                            siltbed_core::api::human::SourceSetAction::Disable => {
                                item.enabled = false;
                            }
                            siltbed_core::api::human::SourceSetAction::SetDir => {
                                item.root_dir = req.root_dir;
                                item.is_default_dir = false;
                            }
                            siltbed_core::api::human::SourceSetAction::ResetDir => {
                                item.is_default_dir = true;
                            }
                        }
                        item.updated_at += 1;
                        Json(item.clone())
                    }
                },
            ),
        )
        .route(
            "/v1/human/embedding",
            post(move || {
                let s = Arc::clone(&s_emb);
                async move {
                    if let Some(st) = s.embedding.lock().unwrap().clone() {
                        (StatusCode::OK, Json(st)).into_response()
                    } else {
                        (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(serde_json::json!({
                                "error": "internal_error",
                                "message": "embedding status unavailable"
                            })),
                        )
                            .into_response()
                    }
                }
            }),
        )
        .route(
            "/v1/human/embedding_reload",
            post(move || {
                let s = Arc::clone(&s_reload);
                async move {
                    s.reload_calls.fetch_add(1, Ordering::SeqCst);
                    let st = s
                        .embedding
                        .lock()
                        .unwrap()
                        .clone()
                        .unwrap_or_else(EmbeddingStatus::off);
                    Json(st)
                }
            }),
        )
        .route(
            "/v1/human/embedding_consent",
            post(move || {
                let s = Arc::clone(&s_con);
                async move {
                    let consent = s.consent.lock().unwrap().clone();
                    let rev = *s.consent_revision.lock().unwrap();
                    Json(HumanEmbeddingConsentResponse {
                        consent,
                        revision: rev,
                        resolved_projects: Vec::new(),
                        stats: siltbed_core::api::human::EgressScopeStats::default(),
                    })
                }
            }),
        )
        .route(
            "/v1/human/embedding_consent_set",
            post(
                move |Json(req): Json<
                    siltbed_core::api::human::HumanEmbeddingConsentSetRequest,
                >| {
                    let s = Arc::clone(&s_con_set);
                    async move {
                        s.consent_set_calls.fetch_add(1, Ordering::SeqCst);
                        let mut rev = s.consent_revision.lock().unwrap();
                        *rev += 1;
                        let c = EmbeddingConsent {
                            spec_id: req.spec_id,
                            endpoint: req.endpoint,
                            model: req.model,
                            include_events: req.include_events,
                            revision: *rev,
                            granted_at: 1_700_000_000_000,
                            allowed_projects: req.project_ids,
                        };
                        *s.consent.lock().unwrap() = Some(c.clone());
                        Json(c)
                    }
                },
            ),
        )
        .route(
            "/v1/human/embedding_consent_revoke",
            post(move || {
                let s = Arc::clone(&s_con_rev);
                async move {
                    s.consent_revoke_calls.fetch_add(1, Ordering::SeqCst);
                    let mut rev = s.consent_revision.lock().unwrap();
                    *rev += 1;
                    *s.consent.lock().unwrap() = None;
                    Json(EmbeddingConsentState {
                        active: None,
                        revision: *rev,
                    })
                }
            }),
        )
        .route(
            "/v1/human/embedding_projects",
            post(|| async {
                Json(HumanEmbeddingProjectsResponse {
                    projects: Vec::new(),
                })
            }),
        );

    let (tx, rx) = oneshot::channel::<()>();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, router)
            .with_graceful_shutdown(async {
                let _ = rx.await;
            })
            .await;
    });
    (tx, handle)
}

#[tokio::test]
async fn presence_matrix_for_every_d3_operation_across_unverified_verified_cancelled_unavailable() {
    let (tmp, paths) = short_temp_paths("sba3m");
    let default_dir = tmp.path().join("def_claude");
    let custom_dir = tmp.path().join("custom_claude");
    fs::create_dir_all(&default_dir).unwrap();
    fs::create_dir_all(&custom_dir).unwrap();

    let spec_hex = "a".repeat(64);
    let silt_log = tmp.path().join("silt_mut.log");
    let list_json_file = tmp.path().join("list.json");
    let initial_list = format!(
        r#"{{"type":"result","ok":true,"config":{{"state":"off","reason":null,"active_profile":null,"active_model":null}},"models":[{{"name":"multilingual-e5-small","dimensions":384,"total_bytes":1000,"downloaded_bytes":1000,"state":"ready","in_use":false}},{{"name":"qwen3-embedding-0.6b","dimensions":1024,"total_bytes":2000,"downloaded_bytes":0,"state":"missing","in_use":false}}],"remotes":[{{"profile":"online","base_url":"https://api.example.com/v1","host":"api.example.com","model":"embed-1","dimensions":512,"min_similarity":0.5,"spec_id":"{spec_hex}","key":"ready","in_use":false}}],"invalid_profiles":[]}}"#
    );
    fs::write(&list_json_file, &initial_list).unwrap();

    let script = format!(
        r#"#!/bin/sh
cmd="$2"
if [ "$cmd" = "list" ]; then
  cat "{}"
  printf '\n'
  exit 0
fi
printf '%s\n' "$*" >> "{}"
if [ "$cmd" = "add" ]; then
  printf '{{"type":"result","ok":true,"remote":{{"profile":"online-2","base_url":"https://api2.example.com/v1","host":"api2.example.com","model":"embed-2","dimensions":512,"min_similarity":0.5,"spec_id":"{}","key":"ready","in_use":false}}}}\n'
  exit 0
fi
if [ "$cmd" = "download" ]; then
  printf '{{"type":"progress","total_done":0,"total_bytes":2000}}\n'
  printf '{{"type":"result","ok":true,"model":"qwen3-embedding-0.6b","total_bytes":2000}}\n'
  exit 0
fi
printf '{{"type":"result","ok":true,"daemon":"reloaded"}}\n'
"#,
        list_json_file.display(),
        silt_log.display(),
        "b".repeat(64),
    );
    install_fake_silt(&paths, &script);

    let daemon_state = MockDaemonState::new(&default_dir);
    let (stop_tx, srv) = spawn_mock_daemon(&paths, &daemon_state);

    // 1. Cancelled & Unavailable: EVERY Mutate & Critical operation sends ZERO RPCs & ZERO mutating `silt`.
    for (outcome, expected_kind) in [
        (PresenceOutcome::Cancelled, AppErrorKind::PresenceCancelled),
        (
            PresenceOutcome::Unavailable,
            AppErrorKind::PresenceUnavailable,
        ),
    ] {
        // Seed matching consent so `use_remote_provider` reaches the presence check.
        *daemon_state.consent.lock().unwrap() = Some(EmbeddingConsent {
            spec_id: spec_hex.clone(),
            endpoint: "https://api.example.com/v1".into(),
            model: "embed-1".into(),
            include_events: false,
            revision: 1,
            granted_at: 1,
            allowed_projects: vec![ProjectId::from_raw("p1")],
        });
        *daemon_state.consent_revision.lock().unwrap() = 1;
        *daemon_state.access.lock().unwrap() = AccessPolicy {
            agent_mode: AgentAccessMode::WriteOnly,
            require_terminal: true,
            updated_at: 1,
        };
        daemon_state.sources.lock().unwrap()[0].enabled = false;
        daemon_state.sources.lock().unwrap()[0].is_default_dir = false;
        daemon_state.sources.lock().unwrap()[0].root_dir = Some(custom_dir.display().to_string());

        let presence = Arc::new(ScriptedPresence::always(outcome));
        let picker = Arc::new(ScriptedPicker::new([DirectoryPickOutcome::Selected(
            default_dir.clone(),
        )]));
        let clock = Arc::new(MockClock::new(10_000));
        let app = SiltbedApp::with_picker_and_clock(
            AppConfig::new(paths.clone(), false),
            presence,
            picker,
            clock,
        );

        let before_acc = daemon_state.access_set_calls.load(Ordering::SeqCst);
        let before_src = daemon_state.source_set_calls.load(Ordering::SeqCst);
        let before_con = daemon_state.consent_set_calls.load(Ordering::SeqCst);
        let before_silt = read_lines(&silt_log).len();

        // Critical: relax access mode.
        assert_eq!(
            app.set_access_policy(SetAccessPolicyInput {
                expected: ExpectedAccessPolicyInput {
                    agent_mode: AgentAccessModeView::WriteOnly,
                    require_terminal: true,
                },
                agent_mode: Some(AgentAccessModeView::Full),
                require_terminal: None,
            })
            .await
            .unwrap_err()
            .kind,
            expected_kind
        );
        // Critical: disable require_terminal.
        assert_eq!(
            app.set_access_policy(SetAccessPolicyInput {
                expected: ExpectedAccessPolicyInput {
                    agent_mode: AgentAccessModeView::WriteOnly,
                    require_terminal: true,
                },
                agent_mode: None,
                require_terminal: Some(false),
            })
            .await
            .unwrap_err()
            .kind,
            expected_kind
        );
        // Mutate: enable source, set source dir, reset source dir.
        let src_exp = ExpectedSourceStateInput {
            enabled: false,
            root_dir: Some(custom_dir.display().to_string()),
            is_default_dir: false,
        };
        assert_eq!(
            app.set_source_enabled(SetSourceEnabledInput {
                provider: "claude_code".into(),
                enabled: true,
                expected: src_exp.clone(),
            })
            .await
            .unwrap_err()
            .kind,
            expected_kind
        );
        assert_eq!(
            app.pick_and_set_source_dir(SetSourceDirInput {
                provider: "claude_code".into(),
                expected: src_exp.clone(),
            })
            .await
            .unwrap_err()
            .kind,
            expected_kind
        );
        assert_eq!(
            app.reset_source_dir(ResetSourceDirInput {
                provider: "claude_code".into(),
                expected: src_exp,
            })
            .await
            .unwrap_err()
            .kind,
            expected_kind
        );
        // Mutate: download & use builtin model.
        assert_eq!(
            app.start_model_download(StartModelDownloadInput {
                model: "qwen3-embedding-0.6b".into(),
                expected_state: BuiltinModelFileStateView::Missing,
            })
            .await
            .unwrap_err()
            .kind,
            expected_kind
        );
        assert_eq!(
            app.use_builtin_model(UseBuiltinModelInput {
                model: "multilingual-e5-small".into(),
                expected_config: ExpectedEmbeddingConfigInput {
                    state: EmbeddingConfigStateView::Off,
                    active_profile: None,
                    active_model: None,
                },
            })
            .await
            .unwrap_err()
            .kind,
            expected_kind
        );
        // Critical: save remote, grant consent, use remote.
        assert_eq!(
            app.save_remote_provider(SaveRemoteProviderInput {
                profile: None,
                expected_spec_id: None,
                base_url: "https://api2.example.com/v1".into(),
                model: "embed-2".into(),
                dimensions: 512,
                min_similarity: 0.5,
                api_key: Some(SecretInput::new("secret-never-sent".into())),
            })
            .await
            .unwrap_err()
            .kind,
            expected_kind
        );
        assert_eq!(
            app.grant_remote_consent(GrantRemoteConsentInput {
                profile: "online".into(),
                expected_spec_id: spec_hex.clone(),
                expected_consent_revision: 1,
                project_ids: vec!["p1".into()],
                include_events: false,
                typed_host: "api.example.com".into(),
            })
            .await
            .unwrap_err()
            .kind,
            expected_kind
        );
        assert_eq!(
            app.use_remote_provider(UseRemoteProviderInput {
                profile: "online".into(),
                expected_spec_id: spec_hex.clone(),
                expected_consent_revision: 1,
                expected_config: ExpectedEmbeddingConfigInput {
                    state: EmbeddingConfigStateView::Off,
                    active_profile: None,
                    active_model: None,
                },
            })
            .await
            .unwrap_err()
            .kind,
            expected_kind
        );

        assert_eq!(
            daemon_state.access_set_calls.load(Ordering::SeqCst),
            before_acc
        );
        assert_eq!(
            daemon_state.source_set_calls.load(Ordering::SeqCst),
            before_src
        );
        assert_eq!(
            daemon_state.consent_set_calls.load(Ordering::SeqCst),
            before_con
        );
        assert_eq!(read_lines(&silt_log).len(), before_silt);
    }

    // 2. Tighten operations NEVER prompt; Mutate shares 5-min window; Critical ALWAYS prompts
    //    even while verified and NEVER extends the 5-min window!
    *daemon_state.access.lock().unwrap() = AccessPolicy {
        agent_mode: AgentAccessMode::Full,
        require_terminal: false,
        updated_at: 1,
    };
    daemon_state.sources.lock().unwrap()[0].enabled = true;
    daemon_state.sources.lock().unwrap()[0].is_default_dir = true;
    daemon_state.sources.lock().unwrap()[0].root_dir = Some(default_dir.display().to_string());

    let presence = Arc::new(ScriptedPresence::always(PresenceOutcome::Verified));
    let picker = Arc::new(ScriptedPicker::new([
        DirectoryPickOutcome::Cancelled,
        DirectoryPickOutcome::Selected(custom_dir.clone()),
    ]));
    let clock = Arc::new(MockClock::new(100_000));
    let app = SiltbedApp::with_picker_and_clock(
        AppConfig::new(paths.clone(), false),
        Arc::clone(&presence) as Arc<dyn PresenceCheck>,
        Arc::clone(&picker) as Arc<dyn DirectoryPicker>,
        Arc::clone(&clock) as Arc<dyn WallClock>,
    );

    // Tighten: Full -> WriteOnly + require_terminal on, disable source, pause download -> 0 prompts!
    app.set_access_policy(SetAccessPolicyInput {
        expected: ExpectedAccessPolicyInput {
            agent_mode: AgentAccessModeView::Full,
            require_terminal: false,
        },
        agent_mode: Some(AgentAccessModeView::WriteOnly),
        require_terminal: Some(true),
    })
    .await
    .unwrap();
    app.set_source_enabled(SetSourceEnabledInput {
        provider: "claude_code".into(),
        enabled: false,
        expected: ExpectedSourceStateInput {
            enabled: true,
            root_dir: Some(default_dir.display().to_string()),
            is_default_dir: true,
        },
    })
    .await
    .unwrap();
    app.pause_model_download().await.unwrap();
    assert_eq!(
        presence.call_count(),
        0,
        "Tighten actions must never prompt"
    );

    // Picker cancelled -> 0 prompts, 0 RPC!
    let cancelled_pick = app
        .pick_and_set_source_dir(SetSourceDirInput {
            provider: "claude_code".into(),
            expected: ExpectedSourceStateInput {
                enabled: false,
                root_dir: Some(default_dir.display().to_string()),
                is_default_dir: true,
            },
        })
        .await
        .unwrap();
    assert_eq!(cancelled_pick, SetSourceDirOutcomeView::Cancelled);
    assert_eq!(presence.call_count(), 0);

    // Mutate #1 (set source dir): prompts ONCE at t=100_000 -> verified until 100_000 + 300_000.
    let picked_res = app
        .pick_and_set_source_dir(SetSourceDirInput {
            provider: "claude_code".into(),
            expected: ExpectedSourceStateInput {
                enabled: false,
                root_dir: Some(default_dir.display().to_string()),
                is_default_dir: true,
            },
        })
        .await
        .unwrap();
    assert!(matches!(
        picked_res,
        SetSourceDirOutcomeView::Updated { .. }
    ));
    assert_eq!(presence.call_count(), 1);
    let canonical_custom = fs::canonicalize(&custom_dir).unwrap();
    assert!(
        presence.prompts()[0].contains(&canonical_custom.display().to_string()),
        "prompt must contain canonical dir: {:?}",
        presence.prompts()
    );
    assert_eq!(picker.initial_dirs()[1], Some(default_dir.clone()));

    let expires_initial = app.presence_status().expires_at.unwrap();
    assert_eq!(expires_initial, 100_000 + PRESENCE_WINDOW_MS);

    // Advance 60s; Mutate #2 (enable source) reuses window without prompting (still 1 call),
    // and extends window to 160_000 + 300_000.
    clock.advance(60_000);
    app.set_source_enabled(SetSourceEnabledInput {
        provider: "claude_code".into(),
        enabled: true,
        expected: ExpectedSourceStateInput {
            enabled: false,
            root_dir: Some(canonical_custom.display().to_string()),
            is_default_dir: false,
        },
    })
    .await
    .unwrap();
    assert_eq!(presence.call_count(), 1);
    let expires_after_mutate = app.presence_status().expires_at.unwrap();
    assert_eq!(expires_after_mutate, 160_000 + PRESENCE_WINDOW_MS);

    // Advance 60s; Critical (`save_remote_provider`) MUST prompt freshly (count -> 2) AND MUST NOT
    // extend `expires_at`! Also assert API key NEVER appears in `silt` argv or Debug!
    clock.advance(60_000);
    let secret_token = "sk-synthetic-secret-must-stay-out-of-argv";
    let secret_in = SecretInput::new(secret_token.into());
    assert!(!format!("{secret_in:?}").contains(secret_token));
    let saved = app
        .save_remote_provider(SaveRemoteProviderInput {
            profile: None,
            expected_spec_id: None,
            base_url: "https://api2.example.com/v1".into(),
            model: "embed-2".into(),
            dimensions: 512,
            min_similarity: 0.5,
            api_key: Some(secret_in),
        })
        .await
        .unwrap();
    assert_eq!(saved.profile, "online-2");
    assert_eq!(
        presence.call_count(),
        2,
        "Critical must always prompt freshly"
    );
    assert_eq!(
        app.presence_status().expires_at,
        Some(expires_after_mutate),
        "Critical must never extend the 5-minute window"
    );
    let logged_silt_args = fs::read_to_string(&silt_log).unwrap();
    assert!(
        !logged_silt_args.contains(secret_token),
        "API key must never appear in silt argv: {logged_silt_args}"
    );

    // `@`, `?`, `#` in base_url rejected BEFORE prompting or spawning `silt`!
    let calls_before_bad_url = presence.call_count();
    let silt_before_bad_url = read_lines(&silt_log).len();
    for bad_url in [
        "https://user:pass@api.example.com/v1",
        "https://api.example.com/v1?key=secret",
        "https://api.example.com/v1#frag",
    ] {
        let err = app
            .save_remote_provider(SaveRemoteProviderInput {
                profile: None,
                expected_spec_id: None,
                base_url: bad_url.into(),
                model: "embed-2".into(),
                dimensions: 512,
                min_similarity: 0.5,
                api_key: None,
            })
            .await
            .unwrap_err();
        assert_eq!(err.code.as_deref(), Some("invalid_base_url"));
    }
    assert_eq!(presence.call_count(), calls_before_bad_url);
    assert_eq!(read_lines(&silt_log).len(), silt_before_bad_url);

    // Unready builtin model refused BEFORE prompting!
    let err = app
        .use_builtin_model(UseBuiltinModelInput {
            model: "qwen3-embedding-0.6b".into(),
            expected_config: ExpectedEmbeddingConfigInput {
                state: EmbeddingConfigStateView::Off,
                active_profile: None,
                active_model: None,
            },
        })
        .await
        .unwrap_err();
    assert_eq!(err.code.as_deref(), Some("model_missing"));
    assert_eq!(presence.call_count(), calls_before_bad_url);

    let _ = stop_tx.send(());
    let _ = srv.await;
}

#[tokio::test]
async fn stale_ui_state_rejected_before_and_during_verification() {
    let (tmp, paths) = short_temp_paths("sba3s");
    let default_dir = tmp.path().join("def_claude");
    let dir_a = tmp.path().join("dir_a");
    let dir_b = tmp.path().join("dir_b");
    fs::create_dir_all(&default_dir).unwrap();
    fs::create_dir_all(&dir_a).unwrap();
    fs::create_dir_all(&dir_b).unwrap();

    let spec_v1 = "1".repeat(64);
    let spec_v2 = "2".repeat(64);
    let list_file = tmp.path().join("list.json");
    let silt_log = tmp.path().join("silt.log");
    let write_list = |spec: &str| {
        let content = format!(
            r#"{{"type":"result","ok":true,"config":{{"state":"off","reason":null,"active_profile":null,"active_model":null}},"models":[],"remotes":[{{"profile":"online","base_url":"https://api.example.com/v1","host":"api.example.com","model":"embed-1","dimensions":512,"min_similarity":0.5,"spec_id":"{spec}","key":"ready","in_use":false}}],"invalid_profiles":[]}}"#
        );
        fs::write(&list_file, content).unwrap();
    };
    write_list(&spec_v1);

    let script = format!(
        r#"#!/bin/sh
if [ "$2" = "list" ]; then
  cat "{}"
  printf '\n'
  exit 0
fi
printf '%s\n' "$*" >> "{}"
printf '{{"type":"result","ok":true,"daemon":"reloaded"}}\n'
"#,
        list_file.display(),
        silt_log.display(),
    );
    install_fake_silt(&paths, &script);

    let st = MockDaemonState::new(&default_dir);
    let (stop_tx, srv) = spawn_mock_daemon(&paths, &st);

    // 1. UI thinks it is tightening (Full -> WriteOnly), but real daemon is already HumanOnly
    //    (so WriteOnly would RELAX!) -> settings_changed, ZERO prompt, ZERO RPC!
    *st.access.lock().unwrap() = AccessPolicy {
        agent_mode: AgentAccessMode::HumanOnly,
        require_terminal: false,
        updated_at: 2,
    };
    let presence = Arc::new(ScriptedPresence::always(PresenceOutcome::Verified));
    let app = SiltbedApp::with_picker_and_clock(
        AppConfig::new(paths.clone(), false),
        Arc::clone(&presence) as Arc<dyn PresenceCheck>,
        Arc::new(ScriptedPicker::new([])),
        Arc::new(MockClock::new(10_000)),
    );
    let err = app
        .set_access_policy(SetAccessPolicyInput {
            expected: ExpectedAccessPolicyInput {
                agent_mode: AgentAccessModeView::Full,
                require_terminal: false,
            },
            agent_mode: Some(AgentAccessModeView::WriteOnly),
            require_terminal: None,
        })
        .await
        .unwrap_err();
    assert_eq!(err.kind, AppErrorKind::DaemonError);
    assert_eq!(err.code.as_deref(), Some("settings_changed"));
    assert_eq!(presence.call_count(), 0);
    assert_eq!(st.access_set_calls.load(Ordering::SeqCst), 0);

    // 2. Access mode changes DURING presence verification -> settings_changed, ZERO RPC!
    {
        let (blocking, release) = BlockingPresence::new();
        let app_b = Arc::new(SiltbedApp::with_picker_and_clock(
            AppConfig::new(paths.clone(), false),
            Arc::clone(&blocking) as Arc<dyn PresenceCheck>,
            Arc::new(ScriptedPicker::new([])),
            Arc::new(MockClock::new(10_000)),
        ));
        let task = tokio::spawn({
            let a = Arc::clone(&app_b);
            async move {
                a.set_access_policy(SetAccessPolicyInput {
                    expected: ExpectedAccessPolicyInput {
                        agent_mode: AgentAccessModeView::HumanOnly,
                        require_terminal: false,
                    },
                    agent_mode: Some(AgentAccessModeView::Full),
                    require_terminal: None,
                })
                .await
            }
        });
        blocking.wait_entered().await;
        // Drift daemon state while verification sheet is open!
        st.access.lock().unwrap().agent_mode = AgentAccessMode::WriteOnly;
        release.send(PresenceOutcome::Verified).unwrap();
        let err = task.await.unwrap().unwrap_err();
        assert_eq!(err.code.as_deref(), Some("settings_changed"));
        assert_eq!(st.access_set_calls.load(Ordering::SeqCst), 0);
    }

    // 3. Source directory changes DURING presence verification -> settings_changed, ZERO RPC!
    {
        let (blocking, release) = BlockingPresence::new();
        let app_b = Arc::new(SiltbedApp::with_picker_and_clock(
            AppConfig::new(paths.clone(), false),
            Arc::clone(&blocking) as Arc<dyn PresenceCheck>,
            Arc::new(ScriptedPicker::new([DirectoryPickOutcome::Selected(
                dir_a.clone(),
            )])),
            Arc::new(MockClock::new(10_000)),
        ));
        let task = tokio::spawn({
            let a = Arc::clone(&app_b);
            let def = default_dir.display().to_string();
            async move {
                a.pick_and_set_source_dir(SetSourceDirInput {
                    provider: "claude_code".into(),
                    expected: ExpectedSourceStateInput {
                        enabled: true,
                        root_dir: Some(def),
                        is_default_dir: true,
                    },
                })
                .await
            }
        });
        blocking.wait_entered().await;
        // Drift source dir while verification sheet is open!
        st.sources.lock().unwrap()[0].root_dir = Some(dir_b.display().to_string());
        st.sources.lock().unwrap()[0].is_default_dir = false;
        release.send(PresenceOutcome::Verified).unwrap();
        let err = task.await.unwrap().unwrap_err();
        assert_eq!(err.code.as_deref(), Some("settings_changed"));
        assert_eq!(st.source_set_calls.load(Ordering::SeqCst), 0);
    }

    // 4. `spec_id` changes BEFORE & DURING verification -> settings_changed, ZERO RPC/silt!
    *st.consent.lock().unwrap() = Some(EmbeddingConsent {
        spec_id: spec_v1.clone(),
        endpoint: "https://api.example.com/v1".into(),
        model: "embed-1".into(),
        include_events: false,
        revision: 1,
        granted_at: 1,
        allowed_projects: vec![ProjectId::from_raw("p1")],
    });
    *st.consent_revision.lock().unwrap() = 1;

    // Before verification: stale expected_spec_id -> settings_changed with 0 prompts.
    let err = app
        .grant_remote_consent(GrantRemoteConsentInput {
            profile: "online".into(),
            expected_spec_id: spec_v2.clone(),
            expected_consent_revision: 1,
            project_ids: vec!["p1".into()],
            include_events: false,
            typed_host: "api.example.com".into(),
        })
        .await
        .unwrap_err();
    assert_eq!(err.code.as_deref(), Some("settings_changed"));
    assert_eq!(presence.call_count(), 0);

    // During verification: `spec_id` drifts from v1 -> v2 while sheet is open.
    {
        let (blocking, release) = BlockingPresence::new();
        let app_b = Arc::new(SiltbedApp::with_picker_and_clock(
            AppConfig::new(paths.clone(), false),
            Arc::clone(&blocking) as Arc<dyn PresenceCheck>,
            Arc::new(ScriptedPicker::new([])),
            Arc::new(MockClock::new(10_000)),
        ));
        let task = tokio::spawn({
            let a = Arc::clone(&app_b);
            let s1 = spec_v1.clone();
            async move {
                a.use_remote_provider(UseRemoteProviderInput {
                    profile: "online".into(),
                    expected_spec_id: s1,
                    expected_consent_revision: 1,
                    expected_config: ExpectedEmbeddingConfigInput {
                        state: EmbeddingConfigStateView::Off,
                        active_profile: None,
                        active_model: None,
                    },
                })
                .await
            }
        });
        blocking.wait_entered().await;
        write_list(&spec_v2);
        release.send(PresenceOutcome::Verified).unwrap();
        let err = task.await.unwrap().unwrap_err();
        assert_eq!(err.code.as_deref(), Some("settings_changed"));
        assert_eq!(read_lines(&silt_log), Vec::<String>::new());
    }

    let _ = stop_tx.send(());
    let _ = srv.await;
}

#[tokio::test]
async fn remote_flow_host_validation_require_terminal_and_zero_connections_before_use() {
    let (tmp, paths) = short_temp_paths("sba3r");
    let home = tmp.path().join("u");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(paths.root()).unwrap();

    // Local TCP fake remote embedding server recording every TCP connection.
    let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = tcp.local_addr().unwrap().port();
    tcp.set_nonblocking(true).unwrap();
    let conns = Arc::new(AtomicUsize::new(0));
    let stop_tcp = Arc::new(AtomicBool::new(false));
    let c_ref = Arc::clone(&conns);
    let s_ref = Arc::clone(&stop_tcp);
    let tcp_thread = std::thread::spawn(move || {
        use std::io::Write;
        while !s_ref.load(Ordering::Acquire) {
            if let Ok((mut stream, _)) = tcp.accept() {
                c_ref.fetch_add(1, Ordering::SeqCst);
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 42\r\nConnection: close\r\n\r\n{\"data\":[{\"index\":0,\"embedding\":[1,0,0,0]}]}",
                );
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    });

    // Real BoundDaemon with one seeded project + one memory.
    let bound = BoundDaemon::bind_with_config(
        DaemonConfig::new(paths.clone()).with_home(Some(home.clone())),
    )
    .unwrap();
    let (stop_tx, stop_rx) = oneshot::channel::<()>();
    let srv = tokio::spawn(async move {
        let _ = bound
            .serve_until(async {
                let _ = stop_rx.await;
            })
            .await;
    });

    // Seed one project + one memory via AgentClient so `embedding_projects` has a real project!
    let agent = siltbed_api::agent::AgentClient::new(paths.clone());
    let ctx = siltbed_core::api::agent::AgentContext {
        provider: "claude_code".into(),
        native_session_id: Some("d3-remote-sess".into()),
        t3_thread_id: None,
        cwd: Some("/work/secret-proj".into()),
        git_remote: None,
        git_common_dir: None,
        git_branch: None,
    };
    let _ = agent
        .remember(&siltbed_core::api::agent::AgentRememberRequest {
            context: ctx.clone(),
            scope: siltbed_core::model::Scope::Project,
            project: siltbed_core::api::rpc::BootstrapProjectSelector::Current,
            lifecycle: siltbed_core::model::Lifecycle::Durable,
            topic_key: None,
            memory_id: None,
            expected_version: None,
            supersedes_memory_id: None,
            category: siltbed_core::model::Category::Fact,
            stance: siltbed_core::model::Stance::Affirmed,
            title: "Secret project note".into(),
            body: "Secret project body".into(),
            reason: "seed".into(),
            quote: None,
            refs: Vec::new(),
            confidence: 1.0,
            valid_from: None,
            valid_to: None,
            expires_at: None,
            idempotency_key: None,
        })
        .await
        .unwrap();
    let boot = agent
        .bootstrap(&siltbed_core::api::agent::AgentBootstrapRequest {
            project: siltbed_core::api::rpc::BootstrapProjectSelector::Current,
            token_budget: None,
            context: ctx,
        })
        .await
        .unwrap();
    let proj_id = boot.project_id.expect("project created");

    // Fake `silt` maintaining a real `state` file and toggling `off` failure on demand.
    let spec_hex = "d".repeat(64);
    let base_url = format!("http://127.0.0.1:{port}/v1");
    let state_file = tmp.path().join("silt_state");
    let fail_off_flag = tmp.path().join("fail_off");
    fs::write(&state_file, "off").unwrap();
    let script = format!(
        r#"#!/bin/sh
cmd="$2"
st="$(cat "{state_file}")"
if [ "$cmd" = "list" ]; then
  if [ "$st" = "off" ]; then
    printf '{{"type":"result","ok":true,"config":{{"state":"off","reason":null,"active_profile":null,"active_model":null}},"models":[],"remotes":[],"invalid_profiles":[]}}\n'
  elif [ "$st" = "saved" ]; then
    printf '{{"type":"result","ok":true,"config":{{"state":"off","reason":null,"active_profile":null,"active_model":null}},"models":[],"remotes":[{{"profile":"online","base_url":"{base_url}","host":"127.0.0.1","model":"embed-v1","dimensions":4,"min_similarity":0.5,"spec_id":"{spec_hex}","key":"none","in_use":false}}],"invalid_profiles":[]}}\n'
  else
    printf '{{"type":"result","ok":true,"config":{{"state":"remote","reason":null,"active_profile":"online","active_model":"embed-v1"}},"models":[],"remotes":[{{"profile":"online","base_url":"{base_url}","host":"127.0.0.1","model":"embed-v1","dimensions":4,"min_similarity":0.5,"spec_id":"{spec_hex}","key":"none","in_use":true}}],"invalid_profiles":[]}}\n'
  fi
  exit 0
fi
if [ "$cmd" = "add" ]; then
  printf 'saved' > "{state_file}"
  printf '{{"type":"result","ok":true,"remote":{{"profile":"online","base_url":"{base_url}","host":"127.0.0.1","model":"embed-v1","dimensions":4,"min_similarity":0.5,"spec_id":"{spec_hex}","key":"none","in_use":false}}}}\n'
  exit 0
fi
if [ "$cmd" = "use" ]; then
  printf 'active' > "{state_file}"
  printf '{{"type":"result","ok":true,"daemon":"reloaded"}}\n'
  exit 0
fi
if [ "$cmd" = "off" ]; then
  if [ -f "{fail_off_flag}" ]; then
    printf '{{"type":"error","code":"config_write_failed"}}\n'
    exit 1
  fi
  printf 'saved' > "{state_file}"
  printf '{{"type":"result","ok":true,"daemon":"reloaded"}}\n'
  exit 0
fi
"#,
        state_file = state_file.display(),
        fail_off_flag = fail_off_flag.display(),
    );
    install_fake_silt(&paths, &script);

    let presence = Arc::new(ScriptedPresence::always(PresenceOutcome::Verified));
    let app = SiltbedApp::with_picker_and_clock(
        AppConfig::new(paths.clone(), false),
        Arc::clone(&presence) as Arc<dyn PresenceCheck>,
        Arc::new(ScriptedPicker::new([])),
        Arc::new(MockClock::new(10_000)),
    );

    // Enable `require_terminal` (Tighten -> 0 prompts!) and verify:
    // - Non-content settings reads STILL work when unverified.
    // - Project-name reads (`embedding_projects`, `embedding_consent_preview`) return PresenceRequired!
    app.set_access_policy(SetAccessPolicyInput {
        expected: ExpectedAccessPolicyInput {
            agent_mode: AgentAccessModeView::Full,
            require_terminal: false,
        },
        agent_mode: None,
        require_terminal: Some(true),
    })
    .await
    .unwrap();
    assert!(!app.presence_status().verified);
    assert!(app.sources().await.is_ok());
    assert!(app.embedding_catalog().await.is_ok());
    assert!(app.embedding_status().await.is_ok());
    assert_eq!(
        app.embedding_projects().await.unwrap_err().kind,
        AppErrorKind::PresenceRequired
    );
    assert_eq!(
        app.embedding_consent_preview(EmbeddingConsentPreviewInput {
            profile: "online".into(),
            project_ids: vec![proj_id.as_str().into()],
            include_events: false,
        })
        .await
        .unwrap_err()
        .kind,
        AppErrorKind::PresenceRequired
    );

    // Step 1: Save remote provider (Critical) -> ZERO connections!
    let saved = app
        .save_remote_provider(SaveRemoteProviderInput {
            profile: None,
            expected_spec_id: None,
            base_url: base_url.clone(),
            model: "embed-v1".into(),
            dimensions: 4,
            min_similarity: 0.5,
            api_key: None,
        })
        .await
        .unwrap();
    assert_eq!(saved.profile, "online");
    assert_eq!(conns.load(Ordering::SeqCst), 0);

    // Reject `use_remote_provider` WITHOUT consent BEFORE prompting!
    let prompts_before = presence.call_count();
    let err = app
        .use_remote_provider(UseRemoteProviderInput {
            profile: "online".into(),
            expected_spec_id: spec_hex.clone(),
            expected_consent_revision: 0,
            expected_config: ExpectedEmbeddingConfigInput {
                state: EmbeddingConfigStateView::Off,
                active_profile: None,
                active_model: None,
            },
        })
        .await
        .unwrap_err();
    assert_eq!(err.code.as_deref(), Some("consent_required"));
    assert_eq!(presence.call_count(), prompts_before);

    // Reject wrong host & extra chars BEFORE prompting!
    for bad_host in ["wrong.example.com", "127.0.0.1/v1", "127.0.0.1 extra"] {
        let err = app
            .grant_remote_consent(GrantRemoteConsentInput {
                profile: "online".into(),
                expected_spec_id: spec_hex.clone(),
                expected_consent_revision: 0,
                project_ids: vec![proj_id.as_str().into()],
                include_events: false,
                typed_host: bad_host.into(),
            })
            .await
            .unwrap_err();
        assert_eq!(err.code.as_deref(), Some("host_mismatch"));
    }
    assert_eq!(presence.call_count(), prompts_before);
    assert_eq!(conns.load(Ordering::SeqCst), 0);

    // Unlock reading to preview projects & consent stats -> still ZERO connections!
    app.verify_presence().await.unwrap();
    let projects_view = app.embedding_projects().await.unwrap();
    assert_eq!(projects_view.projects.len(), 1);
    let preview = app
        .embedding_consent_preview(EmbeddingConsentPreviewInput {
            profile: "online".into(),
            project_ids: vec![proj_id.as_str().into()],
            include_events: false,
        })
        .await
        .unwrap();
    assert_eq!(preview.host, "127.0.0.1");
    assert_eq!(preview.projects.len(), 1);
    assert_eq!(conns.load(Ordering::SeqCst), 0);

    // Step 2: Grant consent with trimmed whitespace around exact host -> ZERO connections!
    let consent_summary = app
        .grant_remote_consent(GrantRemoteConsentInput {
            profile: "online".into(),
            expected_spec_id: spec_hex.clone(),
            expected_consent_revision: 0,
            project_ids: vec![proj_id.as_str().into()],
            include_events: false,
            typed_host: "  127.0.0.1  ".into(),
        })
        .await
        .unwrap();
    assert_eq!(consent_summary.allowed_project_count, 1);
    assert_eq!(consent_summary.matched_profile.as_deref(), Some("online"));
    assert_eq!(conns.load(Ordering::SeqCst), 0);

    // Step 3: Switch to online provider (Critical) -> succeeds!
    let use_res = app
        .use_remote_provider(UseRemoteProviderInput {
            profile: "online".into(),
            expected_spec_id: spec_hex.clone(),
            expected_consent_revision: consent_summary.revision,
            expected_config: ExpectedEmbeddingConfigInput {
                state: EmbeddingConfigStateView::Off,
                active_profile: None,
                active_model: None,
            },
        })
        .await
        .unwrap();
    assert_eq!(use_res.daemon, DaemonReloadStateView::Reloaded);

    // Step 4: Revoke when `off` fails -> consent IS revoked in daemon, `off_error` reported separately!
    fs::write(&fail_off_flag, b"1").unwrap();
    let rev_partial = app
        .revoke_remote_consent(RevokeRemoteConsentInput {
            expected_consent_revision: Some(consent_summary.revision),
        })
        .await
        .unwrap();
    assert!(rev_partial.revoked);
    assert!(!rev_partial.turned_off);
    assert_eq!(
        rev_partial
            .off_error
            .as_ref()
            .and_then(|e| e.code.as_deref()),
        Some("config_write_failed")
    );
    let human = HumanClient::new(paths.clone());
    assert!(
        human
            .embedding_consent(&siltbed_core::api::human::HumanEmbeddingConsentRequest::default())
            .await
            .unwrap()
            .consent
            .is_none(),
        "consent must already be revoked in daemon even when `off` fails"
    );

    let _ = stop_tx.send(());
    let _ = srv.await;
    stop_tcp.store(true, Ordering::Release);
    tcp_thread.join().unwrap();
}

#[tokio::test]
async fn fake_silt_edge_cases_outdated_hang_oversized_garbled_early_exit_and_download_lifecycle() {
    let (tmp, paths) = short_temp_paths("sba3f");
    let default_dir = tmp.path().join("def_claude");
    fs::create_dir_all(&default_dir).unwrap();
    let st = MockDaemonState::new(&default_dir);
    let (stop_tx, srv) = spawn_mock_daemon(&paths, &st);

    let presence = Arc::new(ScriptedPresence::always(PresenceOutcome::Verified));
    let app = SiltbedApp::with_picker_and_clock(
        AppConfig::new(paths.clone(), false).with_silt_timeout(Duration::from_millis(1_500)),
        Arc::clone(&presence) as Arc<dyn PresenceCheck>,
        Arc::new(ScriptedPicker::new([])),
        Arc::new(MockClock::new(10_000)),
    );

    // 1. Outdated `silt` (exit 2, no JSON) -> RouteNotFound + code `silt_outdated`.
    install_fake_silt(&paths, "#!/bin/sh\nexit 2\n");
    let err = app.embedding_catalog().await.unwrap_err();
    assert_eq!(err.kind, AppErrorKind::RouteNotFound);
    assert_eq!(err.code.as_deref(), Some("silt_outdated"));

    // 2. Hanging `silt` -> timeout kills child (no orphan PID!) and returns read_failed / OutcomeUnknown.
    let hang_pid_file = tmp.path().join("hang.pid");
    install_fake_silt(
        &paths,
        &format!(
            "#!/bin/sh\nif [ \"$2\" = \"list\" ]; then\n  printf '{{\"type\":\"result\",\"ok\":true,\"config\":{{\"state\":\"builtin\",\"reason\":null,\"active_profile\":\"local\",\"active_model\":\"multilingual-e5-small\"}},\"models\":[],\"remotes\":[],\"invalid_profiles\":[]}}\\n'\n  exit 0\nfi\necho $$ > \"{}\"\nexec sleep 30\n",
            hang_pid_file.display()
        ),
    );
    let hang_err = app
        .disable_embedding(DisableEmbeddingInput {
            expected_config: Some(ExpectedEmbeddingConfigInput {
                state: EmbeddingConfigStateView::Builtin,
                active_profile: Some("local".into()),
                active_model: Some("multilingual-e5-small".into()),
            }),
        })
        .await
        .unwrap_err();
    assert_eq!(hang_err.kind, AppErrorKind::OutcomeUnknown);
    let hang_pid: i32 = fs::read_to_string(&hang_pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !is_pid_alive(hang_pid),
        "timed-out silt child must be killed"
    );

    // 3. Oversized stdout (> 1 MiB) -> read_failed (for list) and OutcomeUnknown (for off).
    install_fake_silt(
        &paths,
        "#!/bin/sh\ndd if=/dev/zero bs=4096 count=300 2>/dev/null | tr '\\0' 'a'\n",
    );
    let big_read = app.embedding_catalog().await.unwrap_err();
    assert_eq!(big_read.code.as_deref(), Some("silt_read_failed"));

    // 4. Garbled stdout (non-JSON) & early exit without result line -> read_failed / OutcomeUnknown.
    install_fake_silt(&paths, "#!/bin/sh\necho 'not valid json'\nexit 0\n");
    assert_eq!(
        app.embedding_catalog().await.unwrap_err().code.as_deref(),
        Some("silt_read_failed")
    );
    install_fake_silt(
        &paths,
        "#!/bin/sh\nif [ \"$2\" = \"list\" ]; then\n  printf '{\"type\":\"result\",\"ok\":true,\"config\":{\"state\":\"builtin\",\"reason\":null,\"active_profile\":\"local\",\"active_model\":\"multilingual-e5-small\"},\"models\":[],\"remotes\":[],\"invalid_profiles\":[]}\\n'\n  exit 0\nfi\nexit 1\n",
    );
    let early_mut = app
        .disable_embedding(DisableEmbeddingInput {
            expected_config: Some(ExpectedEmbeddingConfigInput {
                state: EmbeddingConfigStateView::Builtin,
                active_profile: Some("local".into()),
                active_model: Some("multilingual-e5-small".into()),
            }),
        })
        .await
        .unwrap_err();
    assert_eq!(early_mut.kind, AppErrorKind::OutcomeUnknown);

    // 5. Background download progress, single-instance `model_busy`, pause kills child PID,
    //    and completing download for an already-active builtin model triggers `embedding_reload`!
    let dl_pid_file = tmp.path().join("dl.pid");
    let dl_finish_flag = tmp.path().join("dl.finish");
    install_fake_silt(
        &paths,
        &format!(
            r#"#!/bin/sh
if [ "$2" = "list" ]; then
  printf '{{"type":"result","ok":true,"config":{{"state":"builtin","reason":null,"active_profile":"local","active_model":"multilingual-e5-small"}},"models":[{{"name":"multilingual-e5-small","dimensions":384,"total_bytes":1000,"downloaded_bytes":0,"state":"missing","in_use":true}}],"remotes":[],"invalid_profiles":[]}}\n'
  exit 0
fi
if [ "$2" = "download" ]; then
  echo $$ > "{}"
  printf '{{"type":"progress","total_done":250,"total_bytes":1000}}\n'
  if [ -f "{}" ]; then
    printf '{{"type":"progress","total_done":1000,"total_bytes":1000}}\n'
    printf '{{"type":"result","ok":true,"model":"multilingual-e5-small","total_bytes":1000}}\n'
    exit 0
  fi
  exec sleep 30
fi
"#,
            dl_pid_file.display(),
            dl_finish_flag.display(),
        ),
    );

    let dl_start = app
        .start_model_download(StartModelDownloadInput {
            model: "multilingual-e5-small".into(),
            expected_state: BuiltinModelFileStateView::Missing,
        })
        .await
        .unwrap();
    assert!(matches!(
        dl_start,
        ModelDownloadStatusView::Downloading { .. }
    ));

    // Wait until progress reaches 250 bytes.
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if matches!(
            app.download_status(),
            ModelDownloadStatusView::Downloading {
                downloaded_bytes: 250,
                ..
            }
        ) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(
        app.download_status(),
        ModelDownloadStatusView::Downloading {
            model: "multilingual-e5-small".into(),
            downloaded_bytes: 250,
            total_bytes: 1000,
        }
    );

    // Concurrent download rejected with `model_busy`!
    let busy = app
        .start_model_download(StartModelDownloadInput {
            model: "multilingual-e5-small".into(),
            expected_state: BuiltinModelFileStateView::Missing,
        })
        .await
        .unwrap_err();
    assert_eq!(busy.code.as_deref(), Some("model_busy"));

    // Pause kills download subprocess cleanly and resets status to Idle.
    let dl_pid: i32 = fs::read_to_string(&dl_pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let paused = app.pause_model_download().await.unwrap();
    assert_eq!(paused, ModelDownloadStatusView::Idle);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !is_pid_alive(dl_pid),
        "paused download child must be killed"
    );

    // Completing download for an active builtin model triggers `embedding_reload`!
    fs::write(&dl_finish_flag, b"1").unwrap();
    let reloads_before = st.reload_calls.load(Ordering::SeqCst);
    app.start_model_download(StartModelDownloadInput {
        model: "multilingual-e5-small".into(),
        expected_state: BuiltinModelFileStateView::Missing,
    })
    .await
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if matches!(
            app.download_status(),
            ModelDownloadStatusView::Completed { .. }
        ) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(
        app.download_status(),
        ModelDownloadStatusView::Completed {
            model: "multilingual-e5-small".into(),
            total_bytes: 1000,
        }
    );
    // `Completed` is published before the follow-up reload, so give the reload time to arrive.
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && st.reload_calls.load(Ordering::SeqCst) == reloads_before {
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(
        st.reload_calls.load(Ordering::SeqCst),
        reloads_before + 1,
        "completing download for active builtin model must reload daemon"
    );

    let _ = stop_tx.send(());
    let _ = srv.await;
}

#[tokio::test]
async fn review_item2_pause_then_immediate_start_cannot_clobber_new_download() {
    let (tmp, paths) = short_temp_paths("sba3r2");
    let default_dir = tmp.path().join("def_claude");
    fs::create_dir_all(&default_dir).unwrap();
    let st = MockDaemonState::new(&default_dir);
    let (stop_tx, srv) = spawn_mock_daemon(&paths, &st);

    // Download #1 finishes quickly and enters a controllable slow post-download `list` (waiting on
    // `release_flag`), while regular `list` calls (from `start_model_download`) return fast.
    // While `pause_model_download` is waiting on download #1 to finish cleaning up, calling
    // `start_model_download` #2 MUST NOT start a second download that gets clobbered by #1!
    let pid_log = tmp.path().join("pids.log");
    let dl1_done = tmp.path().join("dl1_done");
    let slow_list_entered = tmp.path().join("slow_list_entered");
    let slow_list_release = tmp.path().join("slow_list_release");
    let dl_count = tmp.path().join("dl_count");
    let script = format!(
        r#"#!/bin/sh
if [ "$2" = "list" ]; then
  if [ -f "{dl1_done}" ] && [ ! -f "{slow_list_entered}" ]; then
    touch "{slow_list_entered}"
    while [ ! -f "{slow_list_release}" ]; do sleep 0.02; done
  fi
  printf '{{"type":"result","ok":true,"config":{{"state":"off","reason":null,"active_profile":null,"active_model":null}},"models":[{{"name":"multilingual-e5-small","dimensions":384,"total_bytes":1000,"downloaded_bytes":0,"state":"missing","in_use":false}}],"remotes":[],"invalid_profiles":[]}}\n'
  exit 0
fi
if [ "$2" = "download" ]; then
  echo $$ >> "{pid_log}"
  if [ ! -f "{dl_count}" ]; then
    touch "{dl_count}"
    printf '{{"type":"progress","total_done":1000,"total_bytes":1000}}\n'
    printf '{{"type":"result","ok":true,"model":"multilingual-e5-small","total_bytes":1000}}\n'
    touch "{dl1_done}"
    exit 0
  fi
  printf '{{"type":"progress","total_done":100,"total_bytes":1000}}\n'
  exec sleep 30
fi
"#,
        pid_log = pid_log.display(),
        dl1_done = dl1_done.display(),
        slow_list_entered = slow_list_entered.display(),
        slow_list_release = slow_list_release.display(),
        dl_count = dl_count.display(),
    );
    install_fake_silt(&paths, &script);

    let presence = Arc::new(ScriptedPresence::always(PresenceOutcome::Verified));
    let app = Arc::new(SiltbedApp::with_picker_and_clock(
        AppConfig::new(paths.clone(), false),
        Arc::clone(&presence) as Arc<dyn PresenceCheck>,
        Arc::new(ScriptedPicker::new([])),
        Arc::new(MockClock::new(10_000)),
    ));

    app.start_model_download(StartModelDownloadInput {
        model: "multilingual-e5-small".into(),
        expected_state: BuiltinModelFileStateView::Missing,
    })
    .await
    .unwrap();

    // Wait until download #1 is inside its slow teardown/post-download step.
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && !slow_list_entered.exists() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        slow_list_entered.exists(),
        "dl1 must have entered slow list"
    );

    // Start pausing download #1 while it is still active.
    let app_p = Arc::clone(&app);
    let pause_task = tokio::spawn(async move { app_p.pause_model_download().await });
    tokio::task::yield_now().await;

    // Immediately try to start download #2 before releasing #1's slow teardown!
    let race_res = app
        .start_model_download(StartModelDownloadInput {
            model: "multilingual-e5-small".into(),
            expected_state: BuiltinModelFileStateView::Missing,
        })
        .await;

    // Release slow teardown (in case it wasn't already cancelled) and await pause completion.
    fs::write(&slow_list_release, b"1").unwrap();
    let _ = pause_task.await.unwrap().unwrap();

    if race_res.is_ok() {
        // If start #2 succeeded (e.g., because #1 was already cancelled & reaped by the new fix),
        // download #2 MUST still be active (`Downloading`) and NOT clobbered by #1!
        let st_after = app.download_status();
        assert!(
            matches!(st_after, ModelDownloadStatusView::Downloading { .. }),
            "old download #1 clobbered new download #2 status to {st_after:?}"
        );
        app.shutdown_downloads().await;
    } else {
        assert_eq!(race_res.unwrap_err().code.as_deref(), Some("model_busy"));
    }

    // Every spawned download PID must be dead after cleanup.
    tokio::time::sleep(Duration::from_millis(50)).await;
    for line in read_lines(&pid_log) {
        let pid: i32 = line.trim().parse().unwrap();
        assert!(!is_pid_alive(pid), "leaked download child PID {pid}");
    }

    let _ = stop_tx.send(());
    let _ = srv.await;
}

#[tokio::test]
async fn review_item3_cancel_during_post_download_list_stops_promptly_reaps_child_and_keeps_completed()
 {
    let (tmp, paths) = short_temp_paths("sba3r3");
    let default_dir = tmp.path().join("def_claude");
    fs::create_dir_all(&default_dir).unwrap();
    let st = MockDaemonState::new(&default_dir);
    let (stop_tx, srv) = spawn_mock_daemon(&paths, &st);

    let done_flag = tmp.path().join("dl_done");
    let list_pid_file = tmp.path().join("post_list.pid");
    let script = format!(
        r#"#!/bin/sh
if [ "$2" = "list" ]; then
  if [ -f "{done_flag}" ]; then
    echo $$ > "{list_pid_file}"
    exec sleep 30
  fi
  printf '{{"type":"result","ok":true,"config":{{"state":"builtin","reason":null,"active_profile":"local","active_model":"multilingual-e5-small"}},"models":[{{"name":"multilingual-e5-small","dimensions":384,"total_bytes":1000,"downloaded_bytes":0,"state":"missing","in_use":true}}],"remotes":[],"invalid_profiles":[]}}\n'
  exit 0
fi
if [ "$2" = "download" ]; then
  printf '{{"type":"progress","total_done":1000,"total_bytes":1000}}\n'
  printf '{{"type":"result","ok":true,"model":"multilingual-e5-small","total_bytes":1000}}\n'
  touch "{done_flag}"
  exit 0
fi
"#,
        done_flag = done_flag.display(),
        list_pid_file = list_pid_file.display(),
    );
    install_fake_silt(&paths, &script);

    let presence = Arc::new(ScriptedPresence::always(PresenceOutcome::Verified));
    let app = SiltbedApp::with_picker_and_clock(
        AppConfig::new(paths.clone(), false).with_silt_timeout(Duration::from_secs(10)),
        Arc::clone(&presence) as Arc<dyn PresenceCheck>,
        Arc::new(ScriptedPicker::new([])),
        Arc::new(MockClock::new(10_000)),
    );

    app.start_model_download(StartModelDownloadInput {
        model: "multilingual-e5-small".into(),
        expected_state: BuiltinModelFileStateView::Missing,
    })
    .await
    .unwrap();

    // Wait until post-download `silt embedding list` has spawned and started sleeping.
    let deadline = Instant::now() + Duration::from_secs(3);
    // The shell creates the file before writing the PID, so wait for the contents.
    while Instant::now() < deadline
        && fs::read_to_string(&list_pid_file).map_or(true, |s| s.trim().is_empty())
    {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let list_pid: i32 = fs::read_to_string(&list_pid_file)
        .expect("post-download list must have spawned")
        .trim()
        .parse()
        .unwrap();

    // Cancelling now must NOT wait 10s for `list` to time out!
    let status = tokio::time::timeout(Duration::from_millis(800), app.pause_model_download())
        .await
        .expect("cancelling during post-download list must finish promptly")
        .unwrap();
    assert_eq!(
        status,
        ModelDownloadStatusView::Completed {
            model: "multilingual-e5-small".into(),
            total_bytes: 1000,
        },
        "cancelling after download already succeeded must preserve Completed status"
    );
    assert_eq!(app.download_status(), status);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !is_pid_alive(list_pid),
        "post-download `silt list` child must be killed on cancel"
    );

    let _ = stop_tx.send(());
    let _ = srv.await;
}

#[tokio::test]
async fn review_item5_origin_change_without_key_rejected_before_prompt() {
    let (tmp, paths) = short_temp_paths("sba3r5");
    let default_dir = tmp.path().join("def_claude");
    fs::create_dir_all(&default_dir).unwrap();
    let st = MockDaemonState::new(&default_dir);
    let (stop_tx, srv) = spawn_mock_daemon(&paths, &st);

    let spec_hex = "a".repeat(64);
    let script = format!(
        r#"#!/bin/sh
if [ "$2" = "list" ]; then
  printf '{{"type":"result","ok":true,"config":{{"state":"off","reason":null,"active_profile":null,"active_model":null}},"models":[],"remotes":[{{"profile":"online","base_url":"https://api.example.com:8443/v1","host":"api.example.com","model":"embed-v1","dimensions":1536,"min_similarity":0.55,"spec_id":"{spec_hex}","key":"ready","in_use":false}}],"invalid_profiles":[]}}\n'
  exit 0
fi
exit 1
"#
    );
    install_fake_silt(&paths, &script);

    let presence = Arc::new(ScriptedPresence::always(PresenceOutcome::Verified));
    let app = SiltbedApp::with_picker_and_clock(
        AppConfig::new(paths.clone(), false),
        Arc::clone(&presence) as Arc<dyn PresenceCheck>,
        Arc::new(ScriptedPicker::new([])),
        Arc::new(MockClock::new(10_000)),
    );

    // Replace with changed host and NO api_key -> rejected BEFORE presence prompt with `key_required`!
    let err = app
        .save_remote_provider(SaveRemoteProviderInput {
            profile: Some("online".into()),
            expected_spec_id: Some(spec_hex.clone()),
            base_url: "https://other.example.com:8443/v1".into(),
            model: "embed-v1".into(),
            dimensions: 1536,
            min_similarity: 0.55,
            api_key: None,
        })
        .await
        .unwrap_err();
    assert_eq!(err.kind, AppErrorKind::InvalidRequest);
    assert_eq!(err.code.as_deref(), Some("key_required"));
    assert_eq!(
        presence.call_count(),
        0,
        "key_required must be rejected BEFORE presence verification prompt"
    );

    let _ = stop_tx.send(());
    let _ = srv.await;
}

#[tokio::test]
async fn review_item6_tightening_exempt_from_stale_ui_and_partial_access_set() {
    let (tmp, paths) = short_temp_paths("sba3r6");
    let default_dir = tmp.path().join("def_claude");
    fs::create_dir_all(&default_dir).unwrap();
    let st = MockDaemonState::new(&default_dir);
    let (stop_tx, srv) = spawn_mock_daemon(&paths, &st);

    let silt_log = tmp.path().join("silt.log");
    let script = format!(
        r#"#!/bin/sh
echo "$@" >> "{}"
if [ "$2" = "list" ]; then
  printf '{{"type":"result","ok":true,"config":{{"state":"remote","reason":null,"active_profile":"online","active_model":"embed-v1"}},"models":[],"remotes":[],"invalid_profiles":[]}}\n'
  exit 0
fi
if [ "$2" = "off" ]; then
  printf '{{"type":"result","ok":true,"daemon":"reloaded"}}\n'
  exit 0
fi
"#,
        silt_log.display()
    );
    install_fake_silt(&paths, &script);

    let presence = Arc::new(ScriptedPresence::always(PresenceOutcome::Verified));
    let app = SiltbedApp::with_picker_and_clock(
        AppConfig::new(paths.clone(), false),
        Arc::clone(&presence) as Arc<dyn PresenceCheck>,
        Arc::new(ScriptedPicker::new([])),
        Arc::new(MockClock::new(10_000)),
    );

    // 6a: Real is (Full, false), stale UI thought (WriteOnly, false), tightens to (HumanOnly, false).
    // Must succeed without prompt and send ONLY `agent_mode: Some(HumanOnly), require_terminal: None`!
    *st.access.lock().unwrap() = AccessPolicy {
        agent_mode: AgentAccessMode::Full,
        require_terminal: false,
        updated_at: 10,
    };
    let res = app
        .set_access_policy(SetAccessPolicyInput {
            expected: ExpectedAccessPolicyInput {
                agent_mode: AgentAccessModeView::WriteOnly,
                require_terminal: false,
            },
            agent_mode: Some(AgentAccessModeView::HumanOnly),
            require_terminal: None,
        })
        .await
        .unwrap();
    assert_eq!(res.agent_mode, AgentAccessModeView::HumanOnly);
    assert_eq!(presence.call_count(), 0);
    {
        let sent_requests = st.access_set_requests.lock().unwrap();
        assert_eq!(sent_requests.len(), 1);
        assert_eq!(
            sent_requests[0].agent_mode,
            Some(AgentAccessMode::HumanOnly)
        );
        assert_eq!(sent_requests[0].require_terminal, None);
    }

    // 6b: Boundary case — real is (HumanOnly, false), stale UI thought (WriteOnly, false), sends
    // both (WriteOnly, true) -> would RELAX mode -> MUST reject!
    let err = app
        .set_access_policy(SetAccessPolicyInput {
            expected: ExpectedAccessPolicyInput {
                agent_mode: AgentAccessModeView::WriteOnly,
                require_terminal: false,
            },
            agent_mode: Some(AgentAccessModeView::WriteOnly),
            require_terminal: Some(true),
        })
        .await
        .unwrap_err();
    assert_eq!(err.code.as_deref(), Some("settings_changed"));
    assert_eq!(presence.call_count(), 0);
    assert_eq!(st.access_set_calls.load(Ordering::SeqCst), 1);

    // 6c: Already at target (HumanOnly, false) with stale expected -> succeeds with zero RPC.
    let noop = app
        .set_access_policy(SetAccessPolicyInput {
            expected: ExpectedAccessPolicyInput {
                agent_mode: AgentAccessModeView::Full,
                require_terminal: true,
            },
            agent_mode: Some(AgentAccessModeView::HumanOnly),
            require_terminal: Some(false),
        })
        .await
        .unwrap();
    assert_eq!(noop.agent_mode, AgentAccessModeView::HumanOnly);
    assert_eq!(st.access_set_calls.load(Ordering::SeqCst), 1);

    // 6d: Stale `set_source_enabled(false)` succeeds without settings_changed.
    let src_off = app
        .set_source_enabled(SetSourceEnabledInput {
            provider: "claude_code".into(),
            enabled: false,
            expected: ExpectedSourceStateInput {
                enabled: true,
                root_dir: Some("/stale/other/dir".into()),
                is_default_dir: false,
            },
        })
        .await
        .unwrap();
    assert!(!src_off.enabled);

    // 6e: Stale `disable_embedding` succeeds without settings_changed.
    let off_res = app
        .disable_embedding(DisableEmbeddingInput {
            expected_config: Some(ExpectedEmbeddingConfigInput {
                state: EmbeddingConfigStateView::Builtin,
                active_profile: Some("stale".into()),
                active_model: Some("stale-model".into()),
            }),
        })
        .await
        .unwrap();
    assert_eq!(off_res.daemon, DaemonReloadStateView::Reloaded);

    // 6f: Stale `revoke_remote_consent` succeeds without settings_changed.
    let rev = app
        .revoke_remote_consent(RevokeRemoteConsentInput {
            expected_consent_revision: Some(999),
        })
        .await
        .unwrap();
    assert!(rev.revoked);

    let _ = stop_tx.send(());
    let _ = srv.await;
}

#[tokio::test]
async fn review_item7_revoke_runs_before_list_and_reports_list_failure_in_off_error() {
    let (tmp, paths) = short_temp_paths("sba3r7");
    let default_dir = tmp.path().join("def_claude");
    fs::create_dir_all(&default_dir).unwrap();
    let st = MockDaemonState::new(&default_dir);
    let (stop_tx, srv) = spawn_mock_daemon(&paths, &st);

    // Part A: `silt embedding list` hangs for 1s; revoke RPC must arrive IMMEDIATELY before list finishes.
    let list_started = tmp.path().join("list_started");
    let script_hang = format!(
        r#"#!/bin/sh
if [ "$2" = "list" ]; then
  touch "{}"
  sleep 1
  printf '{{"type":"result","ok":true,"config":{{"state":"off","reason":null,"active_profile":null,"active_model":null}},"models":[],"remotes":[],"invalid_profiles":[]}}\n'
  exit 0
fi
"#,
        list_started.display()
    );
    install_fake_silt(&paths, &script_hang);

    let presence = Arc::new(ScriptedPresence::always(PresenceOutcome::Verified));
    let app = Arc::new(SiltbedApp::with_picker_and_clock(
        AppConfig::new(paths.clone(), false),
        Arc::clone(&presence) as Arc<dyn PresenceCheck>,
        Arc::new(ScriptedPicker::new([])),
        Arc::new(MockClock::new(10_000)),
    ));

    let app_r = Arc::clone(&app);
    let rev_task = tokio::spawn(async move {
        app_r
            .revoke_remote_consent(RevokeRemoteConsentInput {
                expected_consent_revision: Some(1),
            })
            .await
    });

    // Wait until `silt list` starts — by that moment, revoke MUST ALREADY have been called!
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && !list_started.exists() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(list_started.exists(), "list must have started");
    assert_eq!(
        st.consent_revoke_calls.load(Ordering::SeqCst),
        1,
        "consent revoke RPC must be sent BEFORE invoking `silt embedding list`"
    );
    let rev_a = rev_task.await.unwrap().unwrap();
    assert!(rev_a.revoked);
    assert!(!rev_a.turned_off);
    assert!(rev_a.off_error.is_none());

    // Part B: `silt embedding list` fails -> revoked=true, turned_off=false, off_error=Some(...)!
    install_fake_silt(&paths, "#!/bin/sh\nexit 1\n");
    let rev_b = app
        .revoke_remote_consent(RevokeRemoteConsentInput {
            expected_consent_revision: None,
        })
        .await
        .unwrap();
    assert!(rev_b.revoked);
    assert!(!rev_b.turned_off);
    assert!(
        rev_b.off_error.is_some(),
        "list failure after revoke must be reported in off_error, not swallowed"
    );

    let _ = stop_tx.send(());
    let _ = srv.await;
}

#[tokio::test]
async fn review_item1_download_exceeding_1mib_progress_completes_while_oversized_line_fails() {
    let (tmp, paths) = short_temp_paths("sba3r1");
    let default_dir = tmp.path().join("def_claude");
    fs::create_dir_all(&default_dir).unwrap();
    let st = MockDaemonState::new(&default_dir);
    let (stop_tx, srv) = spawn_mock_daemon(&paths, &st);

    // Emit ~1.25 MiB of normal progress JSON lines (~20,000 lines * 66 bytes), then result ok:true.
    let script = r#"#!/bin/sh
if [ "$2" = "list" ]; then
  printf '{"type":"result","ok":true,"config":{"state":"off","reason":null,"active_profile":null,"active_model":null},"models":[{"name":"multilingual-e5-small","dimensions":384,"total_bytes":20000,"downloaded_bytes":0,"state":"missing","in_use":false}],"remotes":[],"invalid_profiles":[]}\n'
  exit 0
fi
if [ "$2" = "download" ]; then
  awk 'BEGIN { for (i = 1; i <= 20000; i++) printf "{\"type\":\"progress\",\"total_done\":%d,\"total_bytes\":20000}\n", i }'
  printf '{"type":"result","ok":true,"model":"multilingual-e5-small","total_bytes":20000}\n'
  exit 0
fi
"#;
    install_fake_silt(&paths, script);

    let presence = Arc::new(ScriptedPresence::always(PresenceOutcome::Verified));
    let app = SiltbedApp::with_picker_and_clock(
        AppConfig::new(paths.clone(), false),
        Arc::clone(&presence) as Arc<dyn PresenceCheck>,
        Arc::new(ScriptedPicker::new([])),
        Arc::new(MockClock::new(10_000)),
    );

    app.start_model_download(StartModelDownloadInput {
        model: "multilingual-e5-small".into(),
        expected_state: BuiltinModelFileStateView::Missing,
    })
    .await
    .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if matches!(
            app.download_status(),
            ModelDownloadStatusView::Completed { .. } | ModelDownloadStatusView::Failed { .. }
        ) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(
        app.download_status(),
        ModelDownloadStatusView::Completed {
            model: "multilingual-e5-small".into(),
            total_bytes: 20_000,
        },
        "download streaming > 1 MiB of progress lines must complete cleanly"
    );

    // A single progress line exceeding 64 KiB must still be rejected as `download_failed`.
    let oversized_line_script = r#"#!/bin/sh
if [ "$2" = "list" ]; then
  printf '{"type":"result","ok":true,"config":{"state":"off","reason":null,"active_profile":null,"active_model":null},"models":[{"name":"multilingual-e5-small","dimensions":384,"total_bytes":1000,"downloaded_bytes":0,"state":"missing","in_use":false}],"remotes":[],"invalid_profiles":[]}\n'
  exit 0
fi
if [ "$2" = "download" ]; then
  printf '{"type":"progress","pad":"'
  dd if=/dev/zero bs=1024 count=70 2>/dev/null | tr '\0' 'a'
  printf '"}\n'
  exit 0
fi
"#;
    install_fake_silt(&paths, oversized_line_script);
    app.start_model_download(StartModelDownloadInput {
        model: "multilingual-e5-small".into(),
        expected_state: BuiltinModelFileStateView::Missing,
    })
    .await
    .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if matches!(
            app.download_status(),
            ModelDownloadStatusView::Failed { .. }
        ) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert!(
        matches!(
            app.download_status(),
            ModelDownloadStatusView::Failed { ref code, .. } if code == "download_failed"
        ),
        "single line > 64 KiB must fail: {:?}",
        app.download_status()
    );

    let _ = stop_tx.send(());
    let _ = srv.await;
}

#[tokio::test]
async fn review_item3_shutdown_with_timeout_kills_download_within_budget() {
    let (tmp, paths) = short_temp_paths("sba3r3t");
    let default_dir = tmp.path().join("def_claude");
    fs::create_dir_all(&default_dir).unwrap();
    let st = MockDaemonState::new(&default_dir);
    let (stop_tx, srv) = spawn_mock_daemon(&paths, &st);

    let pid_file = tmp.path().join("dl_to.pid");
    let script = format!(
        r#"#!/bin/sh
if [ "$2" = "list" ]; then
  printf '{{"type":"result","ok":true,"config":{{"state":"off","reason":null,"active_profile":null,"active_model":null}},"models":[{{"name":"multilingual-e5-small","dimensions":384,"total_bytes":1000,"downloaded_bytes":0,"state":"missing","in_use":false}}],"remotes":[],"invalid_profiles":[]}}\n'
  exit 0
fi
if [ "$2" = "download" ]; then
  echo $$ > "{}"
  printf '{{"type":"progress","total_done":100,"total_bytes":1000}}\n'
  exec sleep 30
fi
"#,
        pid_file.display()
    );
    install_fake_silt(&paths, &script);

    let presence = Arc::new(ScriptedPresence::always(PresenceOutcome::Verified));
    let app = SiltbedApp::with_picker_and_clock(
        AppConfig::new(paths.clone(), false),
        Arc::clone(&presence) as Arc<dyn PresenceCheck>,
        Arc::new(ScriptedPicker::new([])),
        Arc::new(MockClock::new(10_000)),
    );

    app.start_model_download(StartModelDownloadInput {
        model: "multilingual-e5-small".into(),
        expected_state: BuiltinModelFileStateView::Missing,
    })
    .await
    .unwrap();

    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline
        && fs::read_to_string(&pid_file).map_or(true, |s| s.trim().is_empty())
    {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let pid: i32 = fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();

    let started = Instant::now();
    app.shutdown_downloads_with_timeout(Duration::from_secs(3))
        .await;
    assert!(started.elapsed() < Duration::from_secs(2));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !is_pid_alive(pid),
        "shutdown_downloads_with_timeout must kill child"
    );

    let _ = stop_tx.send(());
    let _ = srv.await;
}

#[tokio::test]
async fn review_item4_secret_stdin_write_preserves_exact_line_and_redacts_debug() {
    let (tmp, paths) = short_temp_paths("sba3r4");
    let default_dir = tmp.path().join("def_claude");
    fs::create_dir_all(&default_dir).unwrap();
    let st = MockDaemonState::new(&default_dir);
    let (stop_tx, srv) = spawn_mock_daemon(&paths, &st);

    let secret_text = "sk-zero-copy-secret-value-99";
    let sec = SecretInput::new(secret_text.to_string());
    assert_eq!(format!("{sec:?}"), "SecretInput([REDACTED])");

    let stdin_capture = tmp.path().join("stdin.txt");
    let argv_capture = tmp.path().join("argv.txt");
    let spec_hex = "e".repeat(64);
    let script = format!(
        r#"#!/bin/sh
if [ "$2" = "list" ]; then
  printf '{{"type":"result","ok":true,"config":{{"state":"off","reason":null,"active_profile":null,"active_model":null}},"models":[],"remotes":[],"invalid_profiles":[]}}\n'
  exit 0
fi
if [ "$2" = "add" ]; then
  printf '%s\n' "$@" > "{argv}"
  cat > "{stdin_cap}"
  printf '{{"type":"result","ok":true,"remote":{{"profile":"online","base_url":"https://api.example.com/v1","host":"api.example.com","model":"embed-v1","dimensions":1536,"min_similarity":0.55,"spec_id":"{spec_hex}","key":"ready","in_use":false}}}}\n'
  exit 0
fi
"#,
        argv = argv_capture.display(),
        stdin_cap = stdin_capture.display(),
    );
    install_fake_silt(&paths, &script);

    let presence = Arc::new(ScriptedPresence::always(PresenceOutcome::Verified));
    let app = SiltbedApp::with_picker_and_clock(
        AppConfig::new(paths.clone(), false),
        Arc::clone(&presence) as Arc<dyn PresenceCheck>,
        Arc::new(ScriptedPicker::new([])),
        Arc::new(MockClock::new(10_000)),
    );

    let saved = app
        .save_remote_provider(SaveRemoteProviderInput {
            profile: None,
            expected_spec_id: None,
            base_url: "https://api.example.com/v1".into(),
            model: "embed-v1".into(),
            dimensions: 1536,
            min_similarity: 0.55,
            api_key: Some(sec),
        })
        .await
        .unwrap();
    assert_eq!(saved.profile, "online");
    assert_eq!(
        fs::read_to_string(&stdin_capture).unwrap(),
        format!("{secret_text}\n")
    );
    assert!(
        !fs::read_to_string(&argv_capture)
            .unwrap()
            .contains(secret_text),
        "secret must never appear in argv"
    );

    let _ = stop_tx.send(());
    let _ = srv.await;
}

#[tokio::test]
async fn review_item6_relax_sends_only_changed_field_and_item9_uses_readable_writable_label() {
    let (tmp, paths) = short_temp_paths("sba3r69");
    let default_dir = tmp.path().join("def_claude");
    fs::create_dir_all(&default_dir).unwrap();
    let st = MockDaemonState::new(&default_dir);
    *st.access.lock().unwrap() = AccessPolicy {
        agent_mode: AgentAccessMode::WriteOnly,
        require_terminal: false,
        updated_at: 1,
    };
    let (stop_tx, srv) = spawn_mock_daemon(&paths, &st);

    let presence = Arc::new(ScriptedPresence::always(PresenceOutcome::Verified));
    let app = SiltbedApp::with_picker_and_clock(
        AppConfig::new(paths.clone(), false),
        Arc::clone(&presence) as Arc<dyn PresenceCheck>,
        Arc::new(ScriptedPicker::new([])),
        Arc::new(MockClock::new(10_000)),
    );

    let updated = app
        .set_access_policy(SetAccessPolicyInput {
            expected: ExpectedAccessPolicyInput {
                agent_mode: AgentAccessModeView::WriteOnly,
                require_terminal: false,
            },
            agent_mode: Some(AgentAccessModeView::Full),
            require_terminal: None,
        })
        .await
        .unwrap();
    assert_eq!(updated.agent_mode, AgentAccessModeView::Full);

    // Item 9: Full label in prompt must be "可读可写", not "完全开放".
    let prompts = presence.prompts();
    assert_eq!(prompts.len(), 1);
    assert!(
        prompts[0].contains("可读可写"),
        "expected '可读可写' in prompt, got: {}",
        prompts[0]
    );
    assert!(
        !prompts[0].contains("完全开放"),
        "prompt must not use old label '完全开放': {}",
        prompts[0]
    );

    // Item 6: relaxing only `agent_mode` must omit unchanged `require_terminal` (`None`).
    {
        let sent_requests = st.access_set_requests.lock().unwrap();
        assert_eq!(sent_requests.len(), 1);
        assert_eq!(sent_requests[0].agent_mode, Some(AgentAccessMode::Full));
        assert_eq!(sent_requests[0].require_terminal, None);
    }

    let _ = stop_tx.send(());
    let _ = srv.await;
}

#[tokio::test]
async fn review_item6_tighten_turning_into_relax_inside_lock_is_rejected() {
    let (_tmp, paths) = short_temp_paths("sba3r6l");
    fs::create_dir_all(paths.run_dir()).unwrap();
    let sock = paths.validated_daemon_socket().unwrap();
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();

    // First `/v1/human/access` returns Full (so target WriteOnly looks like tightening);
    // second `/v1/human/access` (inside `settings_lock`) returns HumanOnly (so target WriteOnly
    // would RELAX!). Must reject with `settings_changed` and zero `access_set` calls.
    let read_count = Arc::new(AtomicUsize::new(0));
    let set_count = Arc::new(AtomicUsize::new(0));
    let rc = Arc::clone(&read_count);
    let sc = Arc::clone(&set_count);

    let router = Router::new()
        .route(
            "/v1/hello",
            get(|| async {
                Json(HelloResponse {
                    service: "siltbed-memoryd".into(),
                    version: env!("CARGO_PKG_VERSION").into(),
                    rpc_version: RPC_VERSION,
                    store_schema_version: 5,
                    sqlite_version: "3.51.3".into(),
                    pid: std::process::id(),
                })
            }),
        )
        .route(
            "/v1/human/access",
            post(move || {
                let n = rc.fetch_add(1, Ordering::SeqCst);
                async move {
                    let mode = if n == 0 {
                        AgentAccessMode::Full
                    } else {
                        AgentAccessMode::HumanOnly
                    };
                    Json(AccessPolicy {
                        agent_mode: mode,
                        require_terminal: false,
                        updated_at: i64::try_from(n + 1).unwrap(),
                    })
                }
            }),
        )
        .route(
            "/v1/human/access_set",
            post(move || {
                sc.fetch_add(1, Ordering::SeqCst);
                async {
                    Json(AccessPolicy {
                        agent_mode: AgentAccessMode::WriteOnly,
                        require_terminal: false,
                        updated_at: 99,
                    })
                }
            }),
        );

    let (stop_tx, stop_rx) = oneshot::channel::<()>();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, router)
            .with_graceful_shutdown(async {
                let _ = stop_rx.await;
            })
            .await;
    });

    let presence = Arc::new(ScriptedPresence::always(PresenceOutcome::Verified));
    let app = SiltbedApp::with_picker_and_clock(
        AppConfig::new(paths.clone(), false),
        Arc::clone(&presence) as Arc<dyn PresenceCheck>,
        Arc::new(ScriptedPicker::new([])),
        Arc::new(MockClock::new(10_000)),
    );

    let err = app
        .set_access_policy(SetAccessPolicyInput {
            expected: ExpectedAccessPolicyInput {
                agent_mode: AgentAccessModeView::Full,
                require_terminal: false,
            },
            agent_mode: Some(AgentAccessModeView::WriteOnly),
            require_terminal: None,
        })
        .await
        .unwrap_err();
    assert_eq!(err.code.as_deref(), Some("settings_changed"));
    assert_eq!(read_count.load(Ordering::SeqCst), 2);
    assert_eq!(
        set_count.load(Ordering::SeqCst),
        0,
        "must never send tighten permit when in-lock re-read turns action into a relaxation"
    );
    assert_eq!(presence.call_count(), 0);

    let _ = stop_tx.send(());
    let _ = srv.await;
}

#[tokio::test]
async fn review_item8_item10_item11_unchanged_builtin_profiles_and_exhausted_names() {
    let (tmp, paths) = short_temp_paths("sba3r8");
    let default_dir = tmp.path().join("def_claude");
    fs::create_dir_all(&default_dir).unwrap();
    let st = MockDaemonState::new(&default_dir);
    let (stop_tx, srv) = spawn_mock_daemon(&paths, &st);

    // Item 8: `parse_daemon_reload_state` must NOT accept "unchanged" from `silt`.
    assert_eq!(
        crate::silt_runner::parse_daemon_reload_state("unchanged")
            .unwrap_err()
            .kind,
        AppErrorKind::OutcomeUnknown
    );

    let spec_hex = "f".repeat(64);
    *st.consent.lock().unwrap() = Some(EmbeddingConsent {
        spec_id: spec_hex.clone(),
        endpoint: "https://api.example.com/v1".into(),
        model: "embed-v1".into(),
        allowed_projects: vec![ProjectId::from_raw("proj-1")],
        include_events: false,
        granted_at: 100,
        revision: 1,
    });

    let silt_log = tmp.path().join("silt.log");
    let list_json_path = tmp.path().join("list.json");
    let script = format!(
        r#"#!/bin/sh
echo "$@" >> "{log}"
if [ "$2" = "list" ]; then
  cat "{list_json}"
  exit 0
fi
if [ "$2" = "add" ]; then
  last=""
  for arg in "$@"; do last="$arg"; done
  printf '{{"type":"result","ok":true,"remote":{{"profile":"%s","base_url":"https://api.example.com/v1","host":"api.example.com","model":"embed-v1","dimensions":1536,"min_similarity":0.55,"spec_id":"{spec_hex}","key":"none","in_use":false}}}}\n' "$last"
  exit 0
fi
exit 1
"#,
        log = silt_log.display(),
        list_json = list_json_path.display(),
    );
    install_fake_silt(&paths, &script);

    let presence = Arc::new(ScriptedPresence::always(PresenceOutcome::Verified));
    let app = SiltbedApp::with_picker_and_clock(
        AppConfig::new(paths.clone(), false),
        Arc::clone(&presence) as Arc<dyn PresenceCheck>,
        Arc::new(ScriptedPicker::new([])),
        Arc::new(MockClock::new(10_000)),
    );

    // Item 8a: `disable_embedding` when already `off` -> DaemonReloadStateView::Unchanged, no `off`.
    fs::write(
        &list_json_path,
        r#"{"type":"result","ok":true,"config":{"state":"off","reason":null,"active_profile":null,"active_model":null},"models":[],"remotes":[],"builtin_profiles":["online"],"invalid_profiles":[]}
"#,
    )
    .unwrap();
    let off_noop = app
        .disable_embedding(DisableEmbeddingInput {
            expected_config: Some(ExpectedEmbeddingConfigInput {
                state: EmbeddingConfigStateView::Off,
                active_profile: None,
                active_model: None,
            }),
        })
        .await
        .unwrap();
    assert_eq!(off_noop.daemon, DaemonReloadStateView::Unchanged);

    // Item 10: inactive `[embedding.online]` (`kind = "builtin"`) in `builtin_profiles` forces
    // `save_remote_provider` to pick `online-2` instead of colliding with `online`!
    let created = app
        .save_remote_provider(SaveRemoteProviderInput {
            profile: None,
            expected_spec_id: None,
            base_url: "https://api.example.com/v1".into(),
            model: "embed-v1".into(),
            dimensions: 1536,
            min_similarity: 0.55,
            api_key: None,
        })
        .await
        .unwrap();
    assert_eq!(created.profile, "online-2");

    // Item 10 (compat): JSON without `builtin_profiles` field still parses with empty list.
    fs::write(
        &list_json_path,
        format!(
            r#"{{"type":"result","ok":true,"config":{{"state":"builtin","reason":null,"active_profile":"local","active_model":"multilingual-e5-small"}},"models":[{{"name":"multilingual-e5-small","dimensions":384,"total_bytes":1000,"downloaded_bytes":1000,"state":"ready","in_use":true}}],"remotes":[{{"profile":"online","base_url":"https://api.example.com/v1","host":"api.example.com","model":"embed-v1","dimensions":1536,"min_similarity":0.55,"spec_id":"{spec_hex}","key":"none","in_use":true}}],"invalid_profiles":[]}}
"#
        ),
    )
    .unwrap();

    // Item 8b: `use_builtin_model` when already active in BOTH config and live daemon -> Unchanged.
    *st.embedding.lock().unwrap() = Some(EmbeddingStatus {
        state: EmbeddingState::Idle,
        model: Some("multilingual-e5-small".into()),
        dimensions: Some(384),
        remote: None,
        ..EmbeddingStatus::off()
    });
    let p_before = presence.call_count();
    let builtin_noop = app
        .use_builtin_model(UseBuiltinModelInput {
            model: "multilingual-e5-small".into(),
            expected_config: ExpectedEmbeddingConfigInput {
                state: EmbeddingConfigStateView::Builtin,
                active_profile: Some("local".into()),
                active_model: Some("multilingual-e5-small".into()),
            },
        })
        .await
        .unwrap();
    assert_eq!(builtin_noop.daemon, DaemonReloadStateView::Unchanged);
    assert_eq!(presence.call_count(), p_before);

    // Item 8c: `use_remote_provider` when already active in BOTH config and live daemon -> Unchanged.
    *st.embedding.lock().unwrap() = Some(EmbeddingStatus {
        state: EmbeddingState::Idle,
        model: Some("embed-v1".into()),
        dimensions: Some(1536),
        remote: Some(EmbeddingRemoteStatus {
            host: "api.example.com".into(),
            spec_id: Some(spec_hex.clone()),
            consented: true,
            allowed_projects: 1,
            include_events: false,
            withheld_unapproved: 0,
            withheld_secret: 0,
            requests_sent: 0,
            chars_sent: 0,
        }),
        ..EmbeddingStatus::off()
    });
    let remote_noop = app
        .use_remote_provider(UseRemoteProviderInput {
            profile: "online".into(),
            expected_spec_id: spec_hex.clone(),
            expected_consent_revision: 1,
            expected_config: ExpectedEmbeddingConfigInput {
                state: EmbeddingConfigStateView::Builtin,
                active_profile: Some("local".into()),
                active_model: Some("multilingual-e5-small".into()),
            },
        })
        .await
        .unwrap();
    assert_eq!(remote_noop.daemon, DaemonReloadStateView::Unchanged);
    assert_eq!(presence.call_count(), p_before);

    // Verify neither `use` nor `off` was ever invoked for the no-op calls.
    let log_lines = read_lines(&silt_log);
    assert!(
        !log_lines
            .iter()
            .any(|l| l.contains(" use ") || l.contains(" off ")),
        "no-op calls must never invoke silt use/off: {log_lines:?}"
    );

    // Item 11: exhausted online profile name slots return `no_available_profile_name`.
    let full_list = crate::silt_runner::RawListResult {
        config: crate::silt_runner::RawConfigSummary {
            state: "off".into(),
            reason: None,
            active_profile: None,
            active_model: None,
        },
        models: Vec::new(),
        remotes: Vec::new(),
        builtin_profiles: vec!["online".into(), "online-2".into(), "online-3".into()],
        invalid_profiles: Vec::new(),
    };
    let exhaust_err =
        crate::settings::choose_next_online_profile_name_with_limit(&full_list, 4).unwrap_err();
    assert_eq!(exhaust_err.kind, AppErrorKind::InvalidRequest);
    assert_eq!(
        exhaust_err.code.as_deref(),
        Some("no_available_profile_name")
    );

    let _ = stop_tx.send(());
    let _ = srv.await;
}

#[tokio::test]
async fn starting_another_download_right_after_completion_waits_instead_of_model_busy() {
    let (tmp, paths) = short_temp_paths("sba3nx");
    let default_dir = tmp.path().join("def_claude");
    fs::create_dir_all(&default_dir).unwrap();
    let st = MockDaemonState::new(&default_dir);
    let (stop_tx, srv) = spawn_mock_daemon(&paths, &st);

    // The first `list` after download #1 is slow, so its follow-up work outlives `Completed`.
    let done_flag = tmp.path().join("dl_done");
    let script = format!(
        r#"#!/bin/sh
if [ "$2" = "list" ]; then
  if [ -f "{done}" ]; then rm "{done}"; sleep 0.6; fi
  printf '{{"type":"result","ok":true,"config":{{"state":"off","reason":null,"active_profile":null,"active_model":null}},"models":[{{"name":"multilingual-e5-small","dimensions":384,"total_bytes":1000,"downloaded_bytes":0,"state":"missing","in_use":false}}],"remotes":[],"invalid_profiles":[]}}\n'
  exit 0
fi
if [ "$2" = "download" ]; then
  touch "{done}"
  printf '{{"type":"result","ok":true,"model":"multilingual-e5-small","total_bytes":1000}}\n'
  exit 0
fi
"#,
        done = done_flag.display(),
    );
    install_fake_silt(&paths, &script);

    let presence = Arc::new(ScriptedPresence::always(PresenceOutcome::Verified));
    let app = SiltbedApp::with_picker_and_clock(
        AppConfig::new(paths.clone(), false),
        Arc::clone(&presence) as Arc<dyn PresenceCheck>,
        Arc::new(ScriptedPicker::new([])),
        Arc::new(MockClock::new(10_000)),
    );
    let input = || StartModelDownloadInput {
        model: "multilingual-e5-small".into(),
        expected_state: BuiltinModelFileStateView::Missing,
    };

    app.start_model_download(input()).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline
        && !matches!(
            app.download_status(),
            ModelDownloadStatusView::Completed { .. }
        )
    {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    app.start_model_download(input())
        .await
        .expect("a finished download must not make the next one fail as busy");
    app.shutdown_downloads().await;

    let _ = stop_tx.send(());
    let _ = srv.await;
}

#[tokio::test]
async fn blocking1_grant_remote_consent_turns_off_same_provider_confirms_stopped_leaves_other_and_prompts_model()
 {
    let (tmp, paths) = short_temp_paths("sba3b1");
    fs::create_dir_all(paths.run_dir()).unwrap();
    let sock = paths.validated_daemon_socket().unwrap();
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();

    let spec_hex = "a".repeat(64);
    let other_spec_hex = "b".repeat(64);
    let list_json_path = tmp.path().join("list.json");
    let silt_log = tmp.path().join("silt.log");
    let off_ran = tmp.path().join("off_ran");
    let fail_off = tmp.path().join("fail_off");

    let script = format!(
        r#"#!/bin/sh
if [ "$2" = "list" ]; then
  cat "{list_json}"
  exit 0
fi
printf '%s\n' "$*" >> "{log}"
if [ "$2" = "off" ]; then
  if [ -f "{fail_off}" ]; then
    printf '{{"type":"error","code":"config_write_failed"}}\n'
    exit 1
  fi
  touch "{off_ran}"
  printf '{{"type":"result","ok":true,"daemon":"reloaded"}}\n'
  exit 0
fi
exit 1
"#,
        list_json = list_json_path.display(),
        log = silt_log.display(),
        fail_off = fail_off.display(),
        off_ran = off_ran.display(),
    );
    install_fake_silt(&paths, &script);

    // Controllable live daemon state: `/v1/human/embedding` transitions to Off once `off_ran`
    // exists unless `stick_active` is set; returns 500 when `emb_unreadable` is set.
    let live_emb: Arc<Mutex<EmbeddingStatus>> = Arc::new(Mutex::new(EmbeddingStatus {
        state: EmbeddingState::AwaitingConsent,
        model: Some("embed-target".into()),
        dimensions: Some(512),
        remote: Some(EmbeddingRemoteStatus {
            host: "api.example.com".into(),
            spec_id: Some(spec_hex.clone()),
            consented: false,
            allowed_projects: 0,
            include_events: false,
            withheld_unapproved: 0,
            withheld_secret: 0,
            requests_sent: 0,
            chars_sent: 0,
        }),
        ..EmbeddingStatus::off()
    }));
    let stick_active = Arc::new(AtomicBool::new(false));
    let emb_unreadable = Arc::new(AtomicBool::new(false));
    let consent_set_calls = Arc::new(AtomicUsize::new(0));
    let consent_rev = Arc::new(Mutex::new(1i64));
    let consent_val: Arc<Mutex<Option<EmbeddingConsent>>> = Arc::new(Mutex::new(None));

    let emb_state_ref = Arc::clone(&live_emb);
    let sa_ref = Arc::clone(&stick_active);
    let unreadable_ref = Arc::clone(&emb_unreadable);
    let off_ran_srv = off_ran.clone();
    let cs_calls = Arc::clone(&consent_set_calls);
    let c_rev = Arc::clone(&consent_rev);
    let c_val = Arc::clone(&consent_val);
    let c_rev_get = Arc::clone(&consent_rev);
    let c_val_get = Arc::clone(&consent_val);

    let router = Router::new()
        .route(
            "/v1/hello",
            get(|| async {
                Json(HelloResponse {
                    service: "siltbed-memoryd".into(),
                    version: env!("CARGO_PKG_VERSION").into(),
                    rpc_version: RPC_VERSION,
                    store_schema_version: 5,
                    sqlite_version: "3.51.3".into(),
                    pid: std::process::id(),
                })
            }),
        )
        .route(
            "/v1/human/embedding",
            post(move || {
                let e = Arc::clone(&emb_state_ref);
                let sa = Arc::clone(&sa_ref);
                let unreadable = Arc::clone(&unreadable_ref);
                let off_marker = off_ran_srv.clone();
                async move {
                    if unreadable.load(Ordering::SeqCst) {
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(serde_json::json!({"error":"internal_error"})),
                        )
                            .into_response();
                    }
                    let st = if off_marker.exists() && !sa.load(Ordering::SeqCst) {
                        EmbeddingStatus::off()
                    } else {
                        e.lock().unwrap().clone()
                    };
                    (StatusCode::OK, Json(st)).into_response()
                }
            }),
        )
        .route(
            "/v1/human/embedding_consent",
            post(move || {
                let cv = Arc::clone(&c_val_get);
                let cr = Arc::clone(&c_rev_get);
                async move {
                    Json(HumanEmbeddingConsentResponse {
                        consent: cv.lock().unwrap().clone(),
                        revision: *cr.lock().unwrap(),
                        resolved_projects: Vec::new(),
                        stats: siltbed_core::api::human::EgressScopeStats::default(),
                    })
                }
            }),
        )
        .route(
            "/v1/human/embedding_consent_set",
            post(
                move |Json(req): Json<
                    siltbed_core::api::human::HumanEmbeddingConsentSetRequest,
                >| {
                    let calls = Arc::clone(&cs_calls);
                    let cr = Arc::clone(&c_rev);
                    let cv = Arc::clone(&c_val);
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        let mut rev = cr.lock().unwrap();
                        assert_eq!(req.expected_revision, Some(*rev));
                        *rev += 1;
                        let c = EmbeddingConsent {
                            spec_id: req.spec_id,
                            endpoint: req.endpoint,
                            model: req.model,
                            include_events: req.include_events,
                            revision: *rev,
                            granted_at: 1_700_000_000_000,
                            allowed_projects: req.project_ids,
                        };
                        *cv.lock().unwrap() = Some(c.clone());
                        Json(c)
                    }
                },
            ),
        );

    let (stop_tx, stop_rx) = oneshot::channel::<()>();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, router)
            .with_graceful_shutdown(async {
                let _ = stop_rx.await;
            })
            .await;
    });

    let presence = Arc::new(ScriptedPresence::always(PresenceOutcome::Verified));
    let app = SiltbedApp::with_picker_and_clock(
        AppConfig::new(paths.clone(), false),
        Arc::clone(&presence) as Arc<dyn PresenceCheck>,
        Arc::new(ScriptedPicker::new([])),
        Arc::new(MockClock::new(10_000)),
    );

    let write_list_selected = |active_prof: &str, online_in_use: bool, other_in_use: bool| {
        fs::write(
            &list_json_path,
            format!(
                r#"{{"type":"result","ok":true,"config":{{"state":"remote","reason":null,"active_profile":"{active_prof}","active_model":"embed-target"}},"models":[],"remotes":[{{"profile":"online","base_url":"https://api.example.com/v1","host":"api.example.com","model":"embed-target","dimensions":512,"min_similarity":0.5,"spec_id":"{spec_hex}","key":"ready","in_use":{online_in_use}}},{{"profile":"other","base_url":"https://other.example.com/v1","host":"other.example.com","model":"embed-other","dimensions":512,"min_similarity":0.5,"spec_id":"{other_spec_hex}","key":"ready","in_use":{other_in_use}}}],"invalid_profiles":[]}}
"#
            ),
        )
        .unwrap();
    };
    write_list_selected("online", true, false);

    // Case 1a: `off` fails -> returns `remote_still_active` and NEVER sends consent!
    fs::write(&fail_off, b"1").unwrap();
    let err = app
        .grant_remote_consent(GrantRemoteConsentInput {
            profile: "online".into(),
            expected_spec_id: spec_hex.clone(),
            expected_consent_revision: 1,
            project_ids: vec!["p1".into()],
            include_events: false,
            typed_host: "api.example.com".into(),
        })
        .await
        .unwrap_err();
    assert_eq!(err.kind, AppErrorKind::DaemonError);
    assert_eq!(err.code.as_deref(), Some("remote_still_active"));
    assert_eq!(consent_set_calls.load(Ordering::SeqCst), 0);
    // Suggestion 8: consent verification prompt MUST include the model name!
    assert!(
        presence.prompts()[0].contains("embed-target"),
        "consent prompt must include model name, got: {}",
        presence.prompts()[0]
    );
    fs::remove_file(&fail_off).unwrap();

    // Case 1b: `off` succeeds but daemon STILL reports active remote -> `remote_still_active`, 0 consent!
    stick_active.store(true, Ordering::SeqCst);
    let err = app
        .grant_remote_consent(GrantRemoteConsentInput {
            profile: "online".into(),
            expected_spec_id: spec_hex.clone(),
            expected_consent_revision: 1,
            project_ids: vec!["p1".into()],
            include_events: false,
            typed_host: "api.example.com".into(),
        })
        .await
        .unwrap_err();
    assert_eq!(err.code.as_deref(), Some("remote_still_active"));
    assert_eq!(consent_set_calls.load(Ordering::SeqCst), 0);
    let _ = fs::remove_file(&off_ran);
    stick_active.store(false, Ordering::SeqCst);

    // Case 1c: `/v1/human/embedding` is unreadable -> treated as potentially active, cannot confirm
    // stopped -> `remote_still_active`, 0 consent!
    emb_unreadable.store(true, Ordering::SeqCst);
    let err = app
        .grant_remote_consent(GrantRemoteConsentInput {
            profile: "online".into(),
            expected_spec_id: spec_hex.clone(),
            expected_consent_revision: 1,
            project_ids: vec!["p1".into()],
            include_events: false,
            typed_host: "api.example.com".into(),
        })
        .await
        .unwrap_err();
    assert_eq!(err.code.as_deref(), Some("remote_still_active"));
    assert_eq!(consent_set_calls.load(Ordering::SeqCst), 0);
    let _ = fs::remove_file(&off_ran);
    emb_unreadable.store(false, Ordering::SeqCst);

    // Case 1d: Same provider selected & AwaitingConsent -> runs `off`, confirms daemon Off, then consents!
    let summary = app
        .grant_remote_consent(GrantRemoteConsentInput {
            profile: "online".into(),
            expected_spec_id: spec_hex.clone(),
            expected_consent_revision: 1,
            project_ids: vec!["p1".into()],
            include_events: false,
            typed_host: "api.example.com".into(),
        })
        .await
        .unwrap();
    assert!(
        off_ran.exists(),
        "must run silt off before granting consent"
    );
    assert_eq!(consent_set_calls.load(Ordering::SeqCst), 1);
    assert_eq!(summary.revision, 2);

    // Case 1e: A DIFFERENT remote provider is selected & running -> granting consent for `online`
    // MUST NOT call `off` (leaves other provider untouched)!
    let _ = fs::remove_file(&off_ran);
    write_list_selected("other", false, true);
    *live_emb.lock().unwrap() = EmbeddingStatus {
        state: EmbeddingState::Idle,
        model: Some("embed-other".into()),
        dimensions: Some(512),
        remote: Some(EmbeddingRemoteStatus {
            host: "other.example.com".into(),
            spec_id: Some(other_spec_hex.clone()),
            consented: true,
            allowed_projects: 1,
            include_events: false,
            withheld_unapproved: 0,
            withheld_secret: 0,
            requests_sent: 0,
            chars_sent: 0,
        }),
        ..EmbeddingStatus::off()
    };
    let off_before = read_lines(&silt_log).len();
    let summary2 = app
        .grant_remote_consent(GrantRemoteConsentInput {
            profile: "online".into(),
            expected_spec_id: spec_hex.clone(),
            expected_consent_revision: 2,
            project_ids: vec!["p1".into()],
            include_events: false,
            typed_host: "api.example.com".into(),
        })
        .await
        .unwrap();
    assert_eq!(summary2.revision, 3);
    assert!(
        !off_ran.exists(),
        "different active remote provider must not be turned off"
    );
    assert_eq!(read_lines(&silt_log).len(), off_before);

    let _ = stop_tx.send(());
    let _ = srv.await;
}

#[tokio::test]
async fn blocking2_embedding_consent_summary_works_without_silt_and_with_require_terminal() {
    let (tmp, paths) = short_temp_paths("sba3b2");
    let default_dir = tmp.path().join("def_claude");
    fs::create_dir_all(&default_dir).unwrap();
    let st = MockDaemonState::new(&default_dir);
    *st.access.lock().unwrap() = AccessPolicy {
        agent_mode: AgentAccessMode::Full,
        require_terminal: true,
        updated_at: 1,
    };
    *st.consent.lock().unwrap() = Some(EmbeddingConsent {
        spec_id: "c".repeat(64),
        endpoint: "https://api.example.com/v1".into(),
        model: "embed-1".into(),
        include_events: true,
        revision: 7,
        granted_at: 1_700_000_000_000,
        allowed_projects: vec![ProjectId::from_raw("p1"), ProjectId::from_raw("p2")],
    });
    *st.consent_revision.lock().unwrap() = 7;
    let (stop_tx, srv) = spawn_mock_daemon(&paths, &st);

    // Notice: NO `silt` binary installed at all, and presence is unverified (`require_terminal = true`).
    let presence = Arc::new(ScriptedPresence::always(PresenceOutcome::Cancelled));
    let app = SiltbedApp::with_picker_and_clock(
        AppConfig::new(paths.clone(), false),
        Arc::clone(&presence) as Arc<dyn PresenceCheck>,
        Arc::new(ScriptedPicker::new([])),
        Arc::new(MockClock::new(10_000)),
    );

    let state = app.embedding_consent_summary().await.unwrap();
    assert_eq!(state.consent_revision, 7);
    let c = state.consent.expect("active consent");
    assert_eq!(c.spec_id, "c".repeat(64));
    assert_eq!(c.allowed_project_count, 2);
    assert!(c.include_events);
    assert_eq!(
        c.matched_profile, None,
        "embedding_consent_summary must always return matched_profile = None"
    );
    assert_eq!(presence.call_count(), 0);

    // Even with an outdated `silt` (exit 2), `embedding_consent_summary` never invokes `silt`!
    install_fake_silt(&paths, "#!/bin/sh\nexit 2\n");
    let state2 = app.embedding_consent_summary().await.unwrap();
    assert_eq!(state2.consent_revision, 7);
    assert_eq!(state2.consent.unwrap().matched_profile, None);

    let _ = stop_tx.send(());
    let _ = srv.await;
}

#[tokio::test]
async fn blocking3_disable_use_and_revoke_verify_live_daemon_embedding_status() {
    let (tmp, paths) = short_temp_paths("sba3b3");
    let default_dir = tmp.path().join("def_claude");
    fs::create_dir_all(&default_dir).unwrap();
    let st = MockDaemonState::new(&default_dir);
    let spec_hex = "a".repeat(64);
    *st.consent.lock().unwrap() = Some(EmbeddingConsent {
        spec_id: spec_hex.clone(),
        endpoint: "https://api.example.com/v1".into(),
        model: "embed-1".into(),
        include_events: false,
        revision: 3,
        granted_at: 1,
        allowed_projects: vec![ProjectId::from_raw("p1")],
    });
    *st.consent_revision.lock().unwrap() = 3;
    let (stop_tx, srv) = spawn_mock_daemon(&paths, &st);

    let list_json_path = tmp.path().join("list.json");
    let fail_list = tmp.path().join("fail_list");
    let silt_log = tmp.path().join("silt.log");
    let script = format!(
        r#"#!/bin/sh
if [ "$2" = "list" ]; then
  if [ -f "{fail_list}" ]; then
    exit 1
  fi
  cat "{list_json}"
  exit 0
fi
printf '%s\n' "$*" >> "{log}"
printf '{{"type":"result","ok":true,"daemon":"reloaded"}}\n'
"#,
        fail_list = fail_list.display(),
        list_json = list_json_path.display(),
        log = silt_log.display(),
    );
    install_fake_silt(&paths, &script);

    let presence = Arc::new(ScriptedPresence::always(PresenceOutcome::Verified));
    let app = SiltbedApp::with_picker_and_clock(
        AppConfig::new(paths.clone(), false),
        Arc::clone(&presence) as Arc<dyn PresenceCheck>,
        Arc::new(ScriptedPicker::new([])),
        Arc::new(MockClock::new(10_000)),
    );

    // 3a: `disable_embedding` succeeds even when `silt embedding list` fails!
    fs::write(&fail_list, b"1").unwrap();
    let off1 = app
        .disable_embedding(DisableEmbeddingInput {
            expected_config: None,
        })
        .await
        .unwrap();
    assert_eq!(off1.daemon, DaemonReloadStateView::Reloaded);
    fs::remove_file(&fail_list).unwrap();

    // 3b: `disable_embedding` succeeds when config is `invalid`!
    fs::write(
        &list_json_path,
        r#"{"type":"result","ok":true,"config":{"state":"invalid","reason":"invalid_toml","active_profile":null,"active_model":null},"models":[],"remotes":[],"invalid_profiles":[]}
"#,
    )
    .unwrap();
    let off2 = app
        .disable_embedding(DisableEmbeddingInput {
            expected_config: None,
        })
        .await
        .unwrap();
    assert_eq!(off2.daemon, DaemonReloadStateView::Reloaded);

    // 3c: `disable_embedding` when config is `off`, BUT live daemon STILL runs a remote ->
    // MUST run `off` (Reloaded, NOT Unchanged)!
    fs::write(
        &list_json_path,
        r#"{"type":"result","ok":true,"config":{"state":"off","reason":null,"active_profile":null,"active_model":null},"models":[],"remotes":[],"invalid_profiles":[]}
"#,
    )
    .unwrap();
    *st.embedding.lock().unwrap() = Some(EmbeddingStatus {
        state: EmbeddingState::Idle,
        model: Some("embed-1".into()),
        dimensions: Some(512),
        remote: Some(EmbeddingRemoteStatus {
            host: "api.example.com".into(),
            spec_id: Some(spec_hex.clone()),
            consented: true,
            allowed_projects: 1,
            include_events: false,
            withheld_unapproved: 0,
            withheld_secret: 0,
            requests_sent: 0,
            chars_sent: 0,
        }),
        ..EmbeddingStatus::off()
    });
    let off3 = app
        .disable_embedding(DisableEmbeddingInput {
            expected_config: None,
        })
        .await
        .unwrap();
    assert_eq!(off3.daemon, DaemonReloadStateView::Reloaded);

    // 3d: `use_builtin_model` when config says `in_use: true` BUT live daemon is Off ->
    // MUST NOT return Unchanged; runs `silt use`!
    *st.embedding.lock().unwrap() = Some(EmbeddingStatus::off());
    fs::write(
        &list_json_path,
        format!(
            r#"{{"type":"result","ok":true,"config":{{"state":"builtin","reason":null,"active_profile":"local","active_model":"multilingual-e5-small"}},"models":[{{"name":"multilingual-e5-small","dimensions":384,"total_bytes":1000,"downloaded_bytes":1000,"state":"ready","in_use":true}}],"remotes":[{{"profile":"online","base_url":"https://api.example.com/v1","host":"api.example.com","model":"embed-1","dimensions":512,"min_similarity":0.5,"spec_id":"{spec_hex}","key":"ready","in_use":true}}],"invalid_profiles":[]}}
"#
        ),
    )
    .unwrap();
    let use_b = app
        .use_builtin_model(UseBuiltinModelInput {
            model: "multilingual-e5-small".into(),
            expected_config: ExpectedEmbeddingConfigInput {
                state: EmbeddingConfigStateView::Builtin,
                active_profile: Some("local".into()),
                active_model: Some("multilingual-e5-small".into()),
            },
        })
        .await
        .unwrap();
    assert_eq!(use_b.daemon, DaemonReloadStateView::Reloaded);

    // 3e: `use_remote_provider` when config says `in_use: true` BUT live daemon is AwaitingConsent ->
    // MUST NOT return Unchanged; runs `silt use`!
    *st.embedding.lock().unwrap() = Some(EmbeddingStatus {
        state: EmbeddingState::AwaitingConsent,
        model: Some("embed-1".into()),
        dimensions: Some(512),
        remote: Some(EmbeddingRemoteStatus {
            host: "api.example.com".into(),
            spec_id: Some(spec_hex.clone()),
            consented: false,
            allowed_projects: 1,
            include_events: false,
            withheld_unapproved: 0,
            withheld_secret: 0,
            requests_sent: 0,
            chars_sent: 0,
        }),
        ..EmbeddingStatus::off()
    });
    let use_r = app
        .use_remote_provider(UseRemoteProviderInput {
            profile: "online".into(),
            expected_spec_id: spec_hex.clone(),
            expected_consent_revision: 3,
            expected_config: ExpectedEmbeddingConfigInput {
                state: EmbeddingConfigStateView::Builtin,
                active_profile: Some("local".into()),
                active_model: Some("multilingual-e5-small".into()),
            },
        })
        .await
        .unwrap();
    assert_eq!(use_r.daemon, DaemonReloadStateView::Reloaded);

    // 3f: `revoke_remote_consent` when config is `unreadable` or `invalid` -> reports `off_error`!
    for state_name in ["unreadable", "invalid"] {
        fs::write(
            &list_json_path,
            format!(
                r#"{{"type":"result","ok":true,"config":{{"state":"{state_name}","reason":"invalid_toml","active_profile":null,"active_model":null}},"models":[],"remotes":[],"invalid_profiles":[]}}
"#
            ),
        )
        .unwrap();
        let rev = app
            .revoke_remote_consent(RevokeRemoteConsentInput {
                expected_consent_revision: None,
            })
            .await
            .unwrap();
        assert!(rev.revoked);
        assert!(!rev.turned_off);
        assert_eq!(
            rev.off_error.as_ref().and_then(|e| e.code.as_deref()),
            Some("invalid_toml")
        );
    }

    // 3g: `revoke_remote_consent` when config is `off` or `absent` BUT live daemon still has
    // `remote: Some(...)` -> runs `off`, `turned_off = true`!
    for state_name in ["off", "absent"] {
        fs::write(
            &list_json_path,
            format!(
                r#"{{"type":"result","ok":true,"config":{{"state":"{state_name}","reason":null,"active_profile":null,"active_model":null}},"models":[],"remotes":[],"invalid_profiles":[]}}
"#
            ),
        )
        .unwrap();
        *st.embedding.lock().unwrap() = Some(EmbeddingStatus {
            state: EmbeddingState::Idle,
            model: Some("embed-1".into()),
            dimensions: Some(512),
            remote: Some(EmbeddingRemoteStatus {
                host: "api.example.com".into(),
                spec_id: Some(spec_hex.clone()),
                consented: true,
                allowed_projects: 1,
                include_events: false,
                withheld_unapproved: 0,
                withheld_secret: 0,
                requests_sent: 0,
                chars_sent: 0,
            }),
            ..EmbeddingStatus::off()
        });
        let rev = app
            .revoke_remote_consent(RevokeRemoteConsentInput {
                expected_consent_revision: None,
            })
            .await
            .unwrap();
        assert!(rev.revoked);
        assert!(rev.turned_off);
        assert_eq!(rev.daemon, Some(DaemonReloadStateView::Reloaded));
        assert!(rev.off_error.is_none());
    }

    // 3h: `revoke_remote_consent` when config is `off` AND live status is unreadable -> runs `off`!
    *st.embedding.lock().unwrap() = None;
    let rev_unreadable = app
        .revoke_remote_consent(RevokeRemoteConsentInput {
            expected_consent_revision: None,
        })
        .await
        .unwrap();
    assert!(rev_unreadable.revoked);
    assert!(rev_unreadable.turned_off);
    assert_eq!(rev_unreadable.daemon, Some(DaemonReloadStateView::Reloaded));

    let _ = stop_tx.send(());
    let _ = srv.await;
}

#[tokio::test]
async fn blocking4_and_8_silt_error_code_mappings_write_unconfirmed_invalid_arguments_and_outdated()
{
    let (tmp, paths) = short_temp_paths("sba3b4");
    let default_dir = tmp.path().join("def_claude");
    fs::create_dir_all(&default_dir).unwrap();
    let st = MockDaemonState::new(&default_dir);
    let (stop_tx, srv) = spawn_mock_daemon(&paths, &st);

    let presence = Arc::new(ScriptedPresence::always(PresenceOutcome::Verified));
    let app = SiltbedApp::with_picker_and_clock(
        AppConfig::new(paths.clone(), false),
        Arc::clone(&presence) as Arc<dyn PresenceCheck>,
        Arc::new(ScriptedPicker::new([])),
        Arc::new(MockClock::new(10_000)),
    );

    // `write_unconfirmed` from `silt` maps to OutcomeUnknown + code `write_unconfirmed`.
    install_fake_silt(
        &paths,
        r#"#!/bin/sh
if [ "$2" = "list" ]; then
  printf '{"type":"result","ok":true,"config":{"state":"builtin","reason":null,"active_profile":"local","active_model":"multilingual-e5-small"},"models":[],"remotes":[],"invalid_profiles":[]}\n'
  exit 0
fi
printf '{"type":"error","code":"write_unconfirmed"}\n'
exit 1
"#,
    );
    let err = app
        .disable_embedding(DisableEmbeddingInput {
            expected_config: None,
        })
        .await
        .unwrap_err();
    assert_eq!(err.kind, AppErrorKind::OutcomeUnknown);
    assert_eq!(err.code.as_deref(), Some("write_unconfirmed"));

    // `invalid_arguments` from `silt` maps to InvalidRequest + code `invalid_arguments`.
    install_fake_silt(
        &paths,
        "#!/bin/sh\nprintf '{\"type\":\"error\",\"code\":\"invalid_arguments\"}\\n'\nexit 1\n",
    );
    let err_args = app.embedding_catalog().await.unwrap_err();
    assert_eq!(err_args.kind, AppErrorKind::InvalidRequest);
    assert_eq!(err_args.code.as_deref(), Some("invalid_arguments"));

    // Real outdated `silt` (exit 2, no JSON) still maps to RouteNotFound + `silt_outdated`.
    install_fake_silt(
        &paths,
        "#!/bin/sh\necho 'error: unexpected argument' >&2\nexit 2\n",
    );
    let err_old = app.embedding_catalog().await.unwrap_err();
    assert_eq!(err_old.kind, AppErrorKind::RouteNotFound);
    assert_eq!(err_old.code.as_deref(), Some("silt_outdated"));

    let _ = stop_tx.send(());
    let _ = srv.await;
}

#[tokio::test]
async fn blocking5_use_remote_provider_checks_consent_revision_before_during_and_passes_flag() {
    let (tmp, paths) = short_temp_paths("sba3b5");
    let default_dir = tmp.path().join("def_claude");
    fs::create_dir_all(&default_dir).unwrap();
    let st = MockDaemonState::new(&default_dir);
    let spec_hex = "a".repeat(64);
    *st.consent.lock().unwrap() = Some(EmbeddingConsent {
        spec_id: spec_hex.clone(),
        endpoint: "https://api.example.com/v1".into(),
        model: "embed-1".into(),
        include_events: false,
        revision: 4,
        granted_at: 1,
        allowed_projects: vec![ProjectId::from_raw("p1")],
    });
    *st.consent_revision.lock().unwrap() = 4;
    let (stop_tx, srv) = spawn_mock_daemon(&paths, &st);

    let silt_log = tmp.path().join("silt.log");
    let script = format!(
        r#"#!/bin/sh
if [ "$2" = "list" ]; then
  printf '{{"type":"result","ok":true,"config":{{"state":"off","reason":null,"active_profile":null,"active_model":null}},"models":[],"remotes":[{{"profile":"online","base_url":"https://api.example.com/v1","host":"api.example.com","model":"embed-1","dimensions":512,"min_similarity":0.5,"spec_id":"{spec_hex}","key":"ready","in_use":false}}],"invalid_profiles":[]}}\n'
  exit 0
fi
printf '%s\n' "$*" >> "{log}"
printf '{{"type":"result","ok":true,"daemon":"reloaded"}}\n'
"#,
        log = silt_log.display(),
    );
    install_fake_silt(&paths, &script);

    // 5a: Stale `expected_consent_revision` before verification -> settings_changed, 0 prompts!
    let presence = Arc::new(ScriptedPresence::always(PresenceOutcome::Verified));
    let app = SiltbedApp::with_picker_and_clock(
        AppConfig::new(paths.clone(), false),
        Arc::clone(&presence) as Arc<dyn PresenceCheck>,
        Arc::new(ScriptedPicker::new([])),
        Arc::new(MockClock::new(10_000)),
    );
    let err = app
        .use_remote_provider(UseRemoteProviderInput {
            profile: "online".into(),
            expected_spec_id: spec_hex.clone(),
            expected_consent_revision: 3,
            expected_config: ExpectedEmbeddingConfigInput {
                state: EmbeddingConfigStateView::Off,
                active_profile: None,
                active_model: None,
            },
        })
        .await
        .unwrap_err();
    assert_eq!(err.code.as_deref(), Some("settings_changed"));
    assert_eq!(presence.call_count(), 0);
    assert_eq!(read_lines(&silt_log), Vec::<String>::new());

    // 5b: Consent revision changes DURING presence verification -> settings_changed, 0 silt use!
    {
        let (blocking, release) = BlockingPresence::new();
        let app_b = Arc::new(SiltbedApp::with_picker_and_clock(
            AppConfig::new(paths.clone(), false),
            Arc::clone(&blocking) as Arc<dyn PresenceCheck>,
            Arc::new(ScriptedPicker::new([])),
            Arc::new(MockClock::new(10_000)),
        ));
        let task = tokio::spawn({
            let a = Arc::clone(&app_b);
            let s = spec_hex.clone();
            async move {
                a.use_remote_provider(UseRemoteProviderInput {
                    profile: "online".into(),
                    expected_spec_id: s,
                    expected_consent_revision: 4,
                    expected_config: ExpectedEmbeddingConfigInput {
                        state: EmbeddingConfigStateView::Off,
                        active_profile: None,
                        active_model: None,
                    },
                })
                .await
            }
        });
        blocking.wait_entered().await;
        *st.consent_revision.lock().unwrap() = 5;
        st.consent.lock().unwrap().as_mut().unwrap().revision = 5;
        release.send(PresenceOutcome::Verified).unwrap();
        let err = task.await.unwrap().unwrap_err();
        assert_eq!(err.code.as_deref(), Some("settings_changed"));
        assert_eq!(read_lines(&silt_log), Vec::<String>::new());
    }

    // 5c: Matching revision succeeds and passes `--expect-consent-revision=5` to `silt`!
    let ok = app
        .use_remote_provider(UseRemoteProviderInput {
            profile: "online".into(),
            expected_spec_id: spec_hex.clone(),
            expected_consent_revision: 5,
            expected_config: ExpectedEmbeddingConfigInput {
                state: EmbeddingConfigStateView::Off,
                active_profile: None,
                active_model: None,
            },
        })
        .await
        .unwrap();
    assert_eq!(ok.daemon, DaemonReloadStateView::Reloaded);
    let logged = read_lines(&silt_log);
    assert_eq!(logged.len(), 1);
    assert!(
        logged[0].contains("--expect-consent-revision=5"),
        "expected --expect-consent-revision=5 in argv, got: {}",
        logged[0]
    );

    let _ = stop_tx.send(());
    let _ = srv.await;
}

#[tokio::test]
async fn blocking6_set_access_policy_partial_updates_both_none_and_mixed_relax() {
    let (tmp, paths) = short_temp_paths("sba3b6");
    let default_dir = tmp.path().join("def_claude");
    fs::create_dir_all(&default_dir).unwrap();
    let st = MockDaemonState::new(&default_dir);
    let (stop_tx, srv) = spawn_mock_daemon(&paths, &st);

    let presence = Arc::new(ScriptedPresence::always(PresenceOutcome::Verified));
    let app = SiltbedApp::with_picker_and_clock(
        AppConfig::new(paths.clone(), false),
        Arc::clone(&presence) as Arc<dyn PresenceCheck>,
        Arc::new(ScriptedPicker::new([])),
        Arc::new(MockClock::new(10_000)),
    );

    // 6a: Both fields None -> InvalidRequest, 0 prompts, 0 RPCs.
    let err = app
        .set_access_policy(SetAccessPolicyInput {
            expected: ExpectedAccessPolicyInput {
                agent_mode: AgentAccessModeView::WriteOnly,
                require_terminal: false,
            },
            agent_mode: None,
            require_terminal: None,
        })
        .await
        .unwrap_err();
    assert_eq!(err.kind, AppErrorKind::InvalidRequest);
    assert_eq!(presence.call_count(), 0);
    assert_eq!(st.access_set_calls.load(Ordering::SeqCst), 0);

    // 6b: Real daemon is (HumanOnly, false); UI had stale (Full, false) and ONLY clicked
    // `require_terminal = true` (`agent_mode: None`) -> tightening succeeds without prompt,
    // sends ONLY `require_terminal: Some(true)` and preserves `HumanOnly`!
    *st.access.lock().unwrap() = AccessPolicy {
        agent_mode: AgentAccessMode::HumanOnly,
        require_terminal: false,
        updated_at: 2,
    };
    let updated_tighten = app
        .set_access_policy(SetAccessPolicyInput {
            expected: ExpectedAccessPolicyInput {
                agent_mode: AgentAccessModeView::Full,
                require_terminal: false,
            },
            agent_mode: None,
            require_terminal: Some(true),
        })
        .await
        .unwrap();
    assert_eq!(updated_tighten.agent_mode, AgentAccessModeView::HumanOnly);
    assert!(updated_tighten.require_terminal);
    assert_eq!(presence.call_count(), 0);
    {
        let sent_reqs = st.access_set_requests.lock().unwrap();
        assert_eq!(sent_reqs.len(), 1);
        assert_eq!(sent_reqs[0].agent_mode, None);
        assert_eq!(sent_reqs[0].require_terminal, Some(true));
    }

    // 6c: Mixed tighten + relax (both fields given: Full -> WriteOnly AND require_terminal true -> false):
    // treated as Critical relaxation; stale `expected` rejected before prompt; fresh `expected` prompts!
    *st.access.lock().unwrap() = AccessPolicy {
        agent_mode: AgentAccessMode::Full,
        require_terminal: true,
        updated_at: 3,
    };
    let stale_err = app
        .set_access_policy(SetAccessPolicyInput {
            expected: ExpectedAccessPolicyInput {
                agent_mode: AgentAccessModeView::WriteOnly,
                require_terminal: true,
            },
            agent_mode: Some(AgentAccessModeView::WriteOnly),
            require_terminal: Some(false),
        })
        .await
        .unwrap_err();
    assert_eq!(stale_err.code.as_deref(), Some("settings_changed"));
    assert_eq!(presence.call_count(), 0);

    let mixed_ok = app
        .set_access_policy(SetAccessPolicyInput {
            expected: ExpectedAccessPolicyInput {
                agent_mode: AgentAccessModeView::Full,
                require_terminal: true,
            },
            agent_mode: Some(AgentAccessModeView::WriteOnly),
            require_terminal: Some(false),
        })
        .await
        .unwrap();
    assert_eq!(mixed_ok.agent_mode, AgentAccessModeView::WriteOnly);
    assert!(!mixed_ok.require_terminal);
    assert_eq!(presence.call_count(), 1);
    {
        let sent_reqs = st.access_set_requests.lock().unwrap();
        assert_eq!(sent_reqs.len(), 2);
        assert_eq!(sent_reqs[1].agent_mode, Some(AgentAccessMode::WriteOnly));
        assert_eq!(sent_reqs[1].require_terminal, Some(false));
    }

    let _ = stop_tx.send(());
    let _ = srv.await;
}

#[tokio::test]
async fn recheck_item2_grant_remote_consent_spec_id_matrix() {
    let (tmp, paths) = short_temp_paths("sba3rc2");
    fs::create_dir_all(paths.run_dir()).unwrap();
    let sock = paths.validated_daemon_socket().unwrap();
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();

    let spec_a = "a".repeat(64);
    let spec_b_diff_dim = "b".repeat(64);
    let list_json_path = tmp.path().join("list.json");
    let config_selected_path = tmp.path().join("selected.txt");
    let silt_log = tmp.path().join("silt.log");
    let off_ran = tmp.path().join("off_ran");

    let script = format!(
        r#"#!/bin/sh
if [ "$2" = "list" ]; then
  cat "{list_json}"
  exit 0
fi
printf '%s\n' "$*" >> "{log}"
if [ "$2" = "off" ]; then
  touch "{off_ran}"
  printf 'off' > "{sel}"
  printf '{{"type":"result","ok":true,"daemon":"reloaded"}}\n'
  exit 0
fi
exit 1
"#,
        list_json = list_json_path.display(),
        log = silt_log.display(),
        off_ran = off_ran.display(),
        sel = config_selected_path.display(),
    );
    install_fake_silt(&paths, &script);

    let live_emb: Arc<Mutex<Option<EmbeddingStatus>>> = Arc::new(Mutex::new(None));
    let consent_set_calls = Arc::new(AtomicUsize::new(0));
    let consent_rev = Arc::new(Mutex::new(1i64));
    let consent_val: Arc<Mutex<Option<EmbeddingConsent>>> = Arc::new(Mutex::new(None));

    let emb_ref = Arc::clone(&live_emb);
    let off_marker_srv = off_ran.clone();
    let cs_calls = Arc::clone(&consent_set_calls);
    let cr_set = Arc::clone(&consent_rev);
    let cv_set = Arc::clone(&consent_val);
    let cr_get = Arc::clone(&consent_rev);
    let cv_get = Arc::clone(&consent_val);

    let router = Router::new()
        .route(
            "/v1/hello",
            get(|| async {
                Json(HelloResponse {
                    service: "siltbed-memoryd".into(),
                    version: env!("CARGO_PKG_VERSION").into(),
                    rpc_version: RPC_VERSION,
                    store_schema_version: 5,
                    sqlite_version: "3.51.3".into(),
                    pid: std::process::id(),
                })
            }),
        )
        .route(
            "/v1/human/embedding",
            post(move || {
                let e = Arc::clone(&emb_ref);
                let marker = off_marker_srv.clone();
                async move {
                    if marker.exists() {
                        return (StatusCode::OK, Json(EmbeddingStatus::off())).into_response();
                    }
                    match e.lock().unwrap().clone() {
                        Some(st) => (StatusCode::OK, Json(st)).into_response(),
                        None => (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(serde_json::json!({"error":"internal_error"})),
                        )
                            .into_response(),
                    }
                }
            }),
        )
        .route(
            "/v1/human/embedding_consent",
            post(move || {
                let cv = Arc::clone(&cv_get);
                let cr = Arc::clone(&cr_get);
                async move {
                    Json(HumanEmbeddingConsentResponse {
                        consent: cv.lock().unwrap().clone(),
                        revision: *cr.lock().unwrap(),
                        resolved_projects: Vec::new(),
                        stats: siltbed_core::api::human::EgressScopeStats::default(),
                    })
                }
            }),
        )
        .route(
            "/v1/human/embedding_consent_set",
            post(
                move |Json(req): Json<
                    siltbed_core::api::human::HumanEmbeddingConsentSetRequest,
                >| {
                    let calls = Arc::clone(&cs_calls);
                    let cr = Arc::clone(&cr_set);
                    let cv = Arc::clone(&cv_set);
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        let mut rev = cr.lock().unwrap();
                        assert_eq!(req.expected_revision, Some(*rev));
                        *rev += 1;
                        let c = EmbeddingConsent {
                            spec_id: req.spec_id,
                            endpoint: req.endpoint,
                            model: req.model,
                            include_events: req.include_events,
                            revision: *rev,
                            granted_at: 1_700_000_000_000,
                            allowed_projects: req.project_ids,
                        };
                        *cv.lock().unwrap() = Some(c.clone());
                        Json(c)
                    }
                },
            ),
        );

    let (stop_tx, stop_rx) = oneshot::channel::<()>();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, router)
            .with_graceful_shutdown(async {
                let _ = stop_rx.await;
            })
            .await;
    });

    let presence = Arc::new(ScriptedPresence::always(PresenceOutcome::Verified));
    let app = SiltbedApp::with_picker_and_clock(
        AppConfig::new(paths.clone(), false),
        Arc::clone(&presence) as Arc<dyn PresenceCheck>,
        Arc::new(ScriptedPicker::new([])),
        Arc::new(MockClock::new(10_000)),
    );

    let write_list_ab = |active_state: &str,
                         active_prof: Option<&str>,
                         b_spec: &str,
                         b_dims: usize| {
        let active_prof_json =
            active_prof.map_or_else(|| "null".to_string(), |p| format!("\"{p}\""));
        let active_model_json = if active_state == "remote" {
            "\"embed-shared\""
        } else {
            "null"
        };
        let a_in_use = active_prof == Some("prof-a");
        let b_in_use = active_prof == Some("prof-b");
        fs::write(
                &list_json_path,
                format!(
                    r#"{{"type":"result","ok":true,"config":{{"state":"{active_state}","reason":null,"active_profile":{active_prof_json},"active_model":{active_model_json}}},"models":[],"remotes":[{{"profile":"prof-a","base_url":"https://api.example.com/v1","host":"api.example.com","model":"embed-shared","dimensions":512,"min_similarity":0.5,"spec_id":"{spec_a}","key":"ready","in_use":{a_in_use}}},{{"profile":"prof-b","base_url":"https://api.example.com/v1","host":"api.example.com","model":"embed-shared","dimensions":{b_dims},"min_similarity":0.5,"spec_id":"{b_spec}","key":"ready","in_use":{b_in_use}}}],"invalid_profiles":[]}}
"#
                ),
            )
            .unwrap();
        fs::write(&config_selected_path, active_prof.unwrap_or("off")).unwrap();
    };

    let grant_a = |rev: i64| GrantRemoteConsentInput {
        profile: "prof-a".into(),
        expected_spec_id: spec_a.clone(),
        expected_consent_revision: rev,
        project_ids: vec!["p1".into()],
        include_events: false,
        typed_host: "api.example.com".into(),
    };

    // 2a: Config selects B (different spec) AND status unreadable ->
    //     NO off, B untouched, NO consent, error = `remote_state_unknown`.
    write_list_ab("remote", Some("prof-b"), &spec_b_diff_dim, 1536);
    *live_emb.lock().unwrap() = None;
    let err = app.grant_remote_consent(grant_a(1)).await.unwrap_err();
    assert_eq!(err.kind, AppErrorKind::DaemonError);
    assert_eq!(err.code.as_deref(), Some("remote_state_unknown"));
    assert!(!off_ran.exists(), "2a must NOT run off");
    assert_eq!(fs::read_to_string(&config_selected_path).unwrap(), "prof-b");
    assert_eq!(consent_set_calls.load(Ordering::SeqCst), 0);

    // 2b: A & B share host & model but differ in dimensions (different spec_id); config selects B
    //     and daemon runs B -> NO off, B untouched, DOES submit consent for A!
    *live_emb.lock().unwrap() = Some(EmbeddingStatus {
        state: EmbeddingState::Idle,
        model: Some("embed-shared".into()),
        dimensions: Some(1536),
        remote: Some(EmbeddingRemoteStatus {
            host: "api.example.com".into(),
            spec_id: Some(spec_b_diff_dim.clone()),
            consented: true,
            allowed_projects: 1,
            include_events: false,
            withheld_unapproved: 0,
            withheld_secret: 0,
            requests_sent: 0,
            chars_sent: 0,
        }),
        ..EmbeddingStatus::off()
    });
    let c1 = app.grant_remote_consent(grant_a(1)).await.unwrap();
    assert_eq!(c1.revision, 2);
    assert!(
        !off_ran.exists(),
        "2b must NOT run off for B with different dimensions"
    );
    assert_eq!(fs::read_to_string(&config_selected_path).unwrap(), "prof-b");
    assert_eq!(consent_set_calls.load(Ordering::SeqCst), 1);

    // 2c: A & B have different profile names (`prof-a` vs `prof-b`) but SAME spec_id;
    //     config selects B and daemon is running B -> MUST run off, B turned off, DOES submit consent!
    write_list_ab("remote", Some("prof-b"), &spec_a, 512);
    *live_emb.lock().unwrap() = Some(EmbeddingStatus {
        state: EmbeddingState::Idle,
        model: Some("embed-shared".into()),
        dimensions: Some(512),
        remote: Some(EmbeddingRemoteStatus {
            host: "api.example.com".into(),
            spec_id: Some(spec_a.clone()),
            consented: true,
            allowed_projects: 1,
            include_events: false,
            withheld_unapproved: 0,
            withheld_secret: 0,
            requests_sent: 0,
            chars_sent: 0,
        }),
        ..EmbeddingStatus::off()
    });
    let c2 = app.grant_remote_consent(grant_a(2)).await.unwrap();
    assert_eq!(c2.revision, 3);
    assert!(
        off_ran.exists(),
        "2c must run off when B has same spec_id and daemon is running"
    );
    assert_eq!(fs::read_to_string(&config_selected_path).unwrap(), "off");
    assert_eq!(consent_set_calls.load(Ordering::SeqCst), 2);
    fs::remove_file(&off_ran).unwrap();

    // 2d: A & B have different names but SAME spec_id; config selects B while daemon is Off ->
    //     MUST still run off (so B is unselected), DOES submit consent!
    write_list_ab("remote", Some("prof-b"), &spec_a, 512);
    *live_emb.lock().unwrap() = Some(EmbeddingStatus::off());
    let c3 = app.grant_remote_consent(grant_a(3)).await.unwrap();
    assert_eq!(c3.revision, 4);
    assert!(
        off_ran.exists(),
        "2d must run off when B has same spec_id even if daemon is Off"
    );
    assert_eq!(fs::read_to_string(&config_selected_path).unwrap(), "off");
    assert_eq!(consent_set_calls.load(Ordering::SeqCst), 3);
    fs::remove_file(&off_ran).unwrap();

    // 2e: Config is ALREADY off, BUT daemon is STILL running A ->
    //     MUST run off, confirms stopped, DOES submit consent!
    write_list_ab("off", None, &spec_b_diff_dim, 1536);
    *live_emb.lock().unwrap() = Some(EmbeddingStatus {
        state: EmbeddingState::Idle,
        model: Some("embed-shared".into()),
        dimensions: Some(512),
        remote: Some(EmbeddingRemoteStatus {
            host: "api.example.com".into(),
            spec_id: Some(spec_a.clone()),
            consented: true,
            allowed_projects: 1,
            include_events: false,
            withheld_unapproved: 0,
            withheld_secret: 0,
            requests_sent: 0,
            chars_sent: 0,
        }),
        ..EmbeddingStatus::off()
    });
    let c4 = app.grant_remote_consent(grant_a(4)).await.unwrap();
    assert_eq!(c4.revision, 5);
    assert!(
        off_ran.exists(),
        "2e must run off when config is off but daemon still runs A"
    );
    assert_eq!(consent_set_calls.load(Ordering::SeqCst), 4);
    fs::remove_file(&off_ran).unwrap();

    // 2f: Older daemon with `spec_id: None`:
    //     Config selects B -> NO off, B untouched, NO consent, returns `remote_state_unknown`!
    write_list_ab("remote", Some("prof-b"), &spec_b_diff_dim, 1536);
    *live_emb.lock().unwrap() = Some(EmbeddingStatus {
        state: EmbeddingState::Idle,
        model: Some("embed-shared".into()),
        dimensions: Some(512),
        remote: Some(EmbeddingRemoteStatus {
            host: "api.example.com".into(),
            spec_id: None,
            consented: true,
            allowed_projects: 1,
            include_events: false,
            withheld_unapproved: 0,
            withheld_secret: 0,
            requests_sent: 0,
            chars_sent: 0,
        }),
        ..EmbeddingStatus::off()
    });
    let err_old = app.grant_remote_consent(grant_a(5)).await.unwrap_err();
    assert_eq!(err_old.kind, AppErrorKind::DaemonError);
    assert_eq!(err_old.code.as_deref(), Some("remote_state_unknown"));
    assert!(
        !off_ran.exists(),
        "2f must NOT run off when old daemon omits spec_id"
    );
    assert_eq!(fs::read_to_string(&config_selected_path).unwrap(), "prof-b");
    assert_eq!(consent_set_calls.load(Ordering::SeqCst), 4);

    let _ = stop_tx.send(());
    let _ = srv.await;
}

#[tokio::test]
async fn recheck_item3_unified_live_status_matching_across_disable_use_and_revoke() {
    let (tmp, paths) = short_temp_paths("sba3rc3");
    let default_dir = tmp.path().join("def_claude");
    fs::create_dir_all(&default_dir).unwrap();
    let st = MockDaemonState::new(&default_dir);
    let spec_a = "a".repeat(64);
    let spec_b = "b".repeat(64);
    *st.consent.lock().unwrap() = Some(EmbeddingConsent {
        spec_id: spec_a.clone(),
        endpoint: "https://api.example.com/v1".into(),
        model: "embed-1".into(),
        include_events: false,
        revision: 2,
        granted_at: 1,
        allowed_projects: vec![ProjectId::from_raw("p1")],
    });
    *st.consent_revision.lock().unwrap() = 2;
    let (stop_tx, srv) = spawn_mock_daemon(&paths, &st);

    let list_json_path = tmp.path().join("list.json");
    let silt_log = tmp.path().join("silt.log");
    let script = format!(
        r#"#!/bin/sh
if [ "$2" = "list" ]; then
  cat "{list_json}"
  exit 0
fi
printf '%s\n' "$*" >> "{log}"
printf '{{"type":"result","ok":true,"daemon":"reloaded"}}\n'
"#,
        list_json = list_json_path.display(),
        log = silt_log.display(),
    );
    install_fake_silt(&paths, &script);

    let presence = Arc::new(ScriptedPresence::always(PresenceOutcome::Verified));
    let app = SiltbedApp::with_picker_and_clock(
        AppConfig::new(paths.clone(), false),
        Arc::clone(&presence) as Arc<dyn PresenceCheck>,
        Arc::new(ScriptedPicker::new([])),
        Arc::new(MockClock::new(10_000)),
    );

    // 3a: Config is `off`, live daemon is `ConfigInvalid` -> NOT Off -> `disable_embedding` runs `off`!
    fs::write(
        &list_json_path,
        r#"{"type":"result","ok":true,"config":{"state":"off","reason":null,"active_profile":null,"active_model":null},"models":[],"remotes":[],"invalid_profiles":[]}
"#,
    )
    .unwrap();
    *st.embedding.lock().unwrap() = Some(EmbeddingStatus::config_invalid("invalid_toml"));
    let off_res = app
        .disable_embedding(DisableEmbeddingInput {
            expected_config: None,
        })
        .await
        .unwrap();
    assert_eq!(off_res.daemon, DaemonReloadStateView::Reloaded);

    // 3b: Config selects `online` (`in_use: true`) with matching consent, test non-matching live states:
    //     (i) same host & model but DIFFERENT spec_id, (ii) old daemon `spec_id: None`,
    //     (iii) matching spec_id but `consented: false`, (iv) `AwaitingConsent` -> ALL must NOT return Unchanged!
    fs::write(
        &list_json_path,
        format!(
            r#"{{"type":"result","ok":true,"config":{{"state":"remote","reason":null,"active_profile":"online","active_model":"embed-1"}},"models":[],"remotes":[{{"profile":"online","base_url":"https://api.example.com/v1","host":"api.example.com","model":"embed-1","dimensions":512,"min_similarity":0.5,"spec_id":"{spec_a}","key":"ready","in_use":true}}],"invalid_profiles":[]}}
"#
        ),
    )
    .unwrap();
    let use_input = || UseRemoteProviderInput {
        profile: "online".into(),
        expected_spec_id: spec_a.clone(),
        expected_consent_revision: 2,
        expected_config: ExpectedEmbeddingConfigInput {
            state: EmbeddingConfigStateView::Remote,
            active_profile: Some("online".into()),
            active_model: Some("embed-1".into()),
        },
    };
    let non_matching_statuses = [
        // Different spec_id despite same host & model (e.g. different dimensions)
        EmbeddingStatus {
            state: EmbeddingState::Idle,
            model: Some("embed-1".into()),
            dimensions: Some(1536),
            remote: Some(EmbeddingRemoteStatus {
                host: "api.example.com".into(),
                spec_id: Some(spec_b),
                consented: true,
                allowed_projects: 1,
                include_events: false,
                withheld_unapproved: 0,
                withheld_secret: 0,
                requests_sent: 0,
                chars_sent: 0,
            }),
            ..EmbeddingStatus::off()
        },
        // Old daemon omitting spec_id
        EmbeddingStatus {
            state: EmbeddingState::Idle,
            model: Some("embed-1".into()),
            dimensions: Some(512),
            remote: Some(EmbeddingRemoteStatus {
                host: "api.example.com".into(),
                spec_id: None,
                consented: true,
                allowed_projects: 1,
                include_events: false,
                withheld_unapproved: 0,
                withheld_secret: 0,
                requests_sent: 0,
                chars_sent: 0,
            }),
            ..EmbeddingStatus::off()
        },
        // Matching spec_id but consented == false
        EmbeddingStatus {
            state: EmbeddingState::Idle,
            model: Some("embed-1".into()),
            dimensions: Some(512),
            remote: Some(EmbeddingRemoteStatus {
                host: "api.example.com".into(),
                spec_id: Some(spec_a.clone()),
                consented: false,
                allowed_projects: 0,
                include_events: false,
                withheld_unapproved: 0,
                withheld_secret: 0,
                requests_sent: 0,
                chars_sent: 0,
            }),
            ..EmbeddingStatus::off()
        },
        // Matching spec_id but AwaitingConsent
        EmbeddingStatus {
            state: EmbeddingState::AwaitingConsent,
            model: Some("embed-1".into()),
            dimensions: Some(512),
            remote: Some(EmbeddingRemoteStatus {
                host: "api.example.com".into(),
                spec_id: Some(spec_a.clone()),
                consented: false,
                allowed_projects: 0,
                include_events: false,
                withheld_unapproved: 0,
                withheld_secret: 0,
                requests_sent: 0,
                chars_sent: 0,
            }),
            ..EmbeddingStatus::off()
        },
    ];
    for (idx, status) in non_matching_statuses.into_iter().enumerate() {
        *st.embedding.lock().unwrap() = Some(status);
        let res = app.use_remote_provider(use_input()).await.unwrap();
        assert_eq!(
            res.daemon,
            DaemonReloadStateView::Reloaded,
            "case {idx} must NOT return Unchanged when live status does not match"
        );
    }

    // 3c: Only when live daemon is active AND consented == true AND spec_id == spec_a -> Unchanged!
    *st.embedding.lock().unwrap() = Some(EmbeddingStatus {
        state: EmbeddingState::Idle,
        model: Some("embed-1".into()),
        dimensions: Some(512),
        remote: Some(EmbeddingRemoteStatus {
            host: "api.example.com".into(),
            spec_id: Some(spec_a.clone()),
            consented: true,
            allowed_projects: 1,
            include_events: false,
            withheld_unapproved: 0,
            withheld_secret: 0,
            requests_sent: 0,
            chars_sent: 0,
        }),
        ..EmbeddingStatus::off()
    });
    let log_before = read_lines(&silt_log).len();
    let unchanged = app.use_remote_provider(use_input()).await.unwrap();
    assert_eq!(unchanged.daemon, DaemonReloadStateView::Unchanged);
    assert_eq!(read_lines(&silt_log).len(), log_before);

    let _ = stop_tx.send(());
    let _ = srv.await;
}

#[tokio::test]
async fn recheck_item4_revoke_with_builtin_config_and_unreadable_status_reports_remote_state_unknown()
 {
    let (tmp, paths) = short_temp_paths("sba3rc4");
    let default_dir = tmp.path().join("def_claude");
    fs::create_dir_all(&default_dir).unwrap();
    let st = MockDaemonState::new(&default_dir);
    *st.embedding.lock().unwrap() = None; // Simulate unreadable `/v1/human/embedding`.
    let (stop_tx, srv) = spawn_mock_daemon(&paths, &st);

    install_fake_silt(
        &paths,
        r#"#!/bin/sh
if [ "$2" = "list" ]; then
  printf '{"type":"result","ok":true,"config":{"state":"builtin","reason":null,"active_profile":"local","active_model":"multilingual-e5-small"},"models":[],"remotes":[],"invalid_profiles":[]}\n'
  exit 0
fi
exit 1
"#,
    );

    let presence = Arc::new(ScriptedPresence::always(PresenceOutcome::Verified));
    let app = SiltbedApp::with_picker_and_clock(
        AppConfig::new(paths.clone(), false),
        Arc::clone(&presence) as Arc<dyn PresenceCheck>,
        Arc::new(ScriptedPicker::new([])),
        Arc::new(MockClock::new(10_000)),
    );

    let rev = app
        .revoke_remote_consent(RevokeRemoteConsentInput {
            expected_consent_revision: None,
        })
        .await
        .unwrap();
    assert!(rev.revoked);
    assert!(!rev.turned_off);
    let err = rev
        .off_error
        .expect("builtin config with unreadable live status must populate off_error");
    assert_eq!(err.kind, AppErrorKind::DaemonError);
    assert_eq!(err.code.as_deref(), Some("remote_state_unknown"));
    assert_eq!(
        err.message,
        "没能确认后台服务现在有没有在用这个在线供应商。"
    );

    let _ = stop_tx.send(());
    let _ = srv.await;
}

#[tokio::test]
async fn recheck_item6_disable_require_terminal_prompt_explains_both_cli_and_client() {
    let (tmp, paths) = short_temp_paths("sba3rc6");
    let default_dir = tmp.path().join("def_claude");
    fs::create_dir_all(&default_dir).unwrap();
    let st = MockDaemonState::new(&default_dir);
    let (stop_tx, srv) = spawn_mock_daemon(&paths, &st);

    let presence = Arc::new(ScriptedPresence::always(PresenceOutcome::Verified));
    let app = SiltbedApp::with_picker_and_clock(
        AppConfig::new(paths.clone(), false),
        Arc::clone(&presence) as Arc<dyn PresenceCheck>,
        Arc::new(ScriptedPicker::new([])),
        Arc::new(MockClock::new(10_000)),
    );

    // 1. Standalone disabling of `require_terminal`.
    *st.access.lock().unwrap() = AccessPolicy {
        agent_mode: AgentAccessMode::WriteOnly,
        require_terminal: true,
        updated_at: 1,
    };
    app.set_access_policy(SetAccessPolicyInput {
        expected: ExpectedAccessPolicyInput {
            agent_mode: AgentAccessModeView::WriteOnly,
            require_terminal: true,
        },
        agent_mode: None,
        require_terminal: Some(false),
    })
    .await
    .unwrap();

    // 2. Combined mode relaxation + disabling of `require_terminal`.
    *st.access.lock().unwrap() = AccessPolicy {
        agent_mode: AgentAccessMode::WriteOnly,
        require_terminal: true,
        updated_at: 2,
    };
    app.set_access_policy(SetAccessPolicyInput {
        expected: ExpectedAccessPolicyInput {
            agent_mode: AgentAccessModeView::WriteOnly,
            require_terminal: true,
        },
        agent_mode: Some(AgentAccessModeView::Full),
        require_terminal: Some(false),
    })
    .await
    .unwrap();

    let prompts = presence.prompts();
    assert_eq!(prompts.len(), 2);
    for (idx, p) in prompts.iter().enumerate() {
        assert!(
            p.contains("命令行读取不再要求在终端里"),
            "prompt {idx} must explain CLI impact, got: {p}"
        );
        assert!(
            p.contains("客户端看正文不再先验证"),
            "prompt {idx} must explain desktop client impact, got: {p}"
        );
    }

    let _ = stop_tx.send(());
    let _ = srv.await;
}
