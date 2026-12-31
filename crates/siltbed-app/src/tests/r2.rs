#![cfg(unix)]
#![allow(clippy::too_many_lines)]

//! Comprehensive tests for Phase 3 R2 Background Reflection desktop backend in `siltbed-app`
//! (`docs/REFLECT_PLAN.md` §11.2, §11.4, §11.5).

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use siltbed_api::agent::AgentClient;
use siltbed_core::api::agent::{AgentContext, AgentRememberRequest};
use siltbed_core::api::human::{
    AccessPolicy, HumanMemoryHistoryRequest, HumanOpenRequest, HumanReflectConsentSetRequest,
    HumanReflectRequest, HumanReflectResponse, HumanReflectRunResponse, HumanReviewRequest,
    HumanReviewResponse, MemoryHistory, MemoryHistoryOutcome, MemoryVersionProvenance,
    ReflectConsentPreview, ReflectSourceStatus, ReflectStatus, ReflectWorkerState,
};
use siltbed_core::api::memory::{DismissOutcome, PendingReviewItem, RememberOutcome};
use siltbed_core::api::read::{MemoryDetail, ProjectSummary, VersionDetail, VersionMeta};
use siltbed_core::api::rpc::{
    BootstrapProjectSelector, ErrorBody, ErrorEnvelope, HelloResponse, OpenOutcome, RPC_VERSION,
};
use siltbed_core::ids::{MemoryId, ProjectId, VersionId};
use siltbed_core::model::{
    AgentAccessMode, AuthorKind, Category, HeadState, Lifecycle, ProjectKind, Scope,
    SourceProvider, Stance,
};
use siltbed_core::paths::SiltbedPaths;
use siltbed_core::reflect::{
    ReflectConsent, ReflectConsentSource, ReflectConsentState, ReflectEngineKind,
};
use siltbed_daemon::{BoundDaemon, DaemonConfig};
use tokio::sync::oneshot;

use crate::d3_types::{DaemonReloadStateView, SecretInput};
use crate::error::{AppErrorKind, translate_error_code};
use crate::gate::{PRESENCE_WINDOW_MS, PresenceOutcome};
use crate::reflect_types::{
    AssignReflectSourceInput, GrantReflectConsentInput, GrantReflectConsentSourceInput,
    ReflectConsentPreviewInput, ReflectLocalAgentKindView, ReflectSourceProviderView,
    ReflectStatusView, ReflectTestStatusView, ReflectWorkerStateView, SaveReflectApiInput,
    SetReflectAgentInput, TestReflectEngineInput,
};
use crate::tests::{BlockingPresence, MockClock, ScriptedPresence, short_temp_paths};
use crate::types::{
    BatchDismissInput, BatchDismissItemInput, BatchDismissItemStatus, BatchDismissSkipReason,
    ExpectedMemoryStateInput, HeadStateView, MemoryDetailInput, MemoryDetailOutcomeView,
    ReviewFilterInput,
};
use crate::{AppConfig, SiltbedApp};

fn install_fake_silt(paths: &SiltbedPaths, script: &str) -> PathBuf {
    let bin_dir = paths.root().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let bin = bin_dir.join("silt");
    fs::write(&bin, script).unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).unwrap();
    bin
}

fn hello_response() -> HelloResponse {
    HelloResponse {
        service: "siltbed-memoryd".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        rpc_version: RPC_VERSION,
        store_schema_version: 6,
        sqlite_version: "3.51.3".into(),
        pid: std::process::id(),
    }
}

struct MockServer {
    stop_tx: Option<oneshot::Sender<()>>,
    handle: tokio::task::JoinHandle<()>,
}

impl MockServer {
    fn start(paths: &SiltbedPaths, router: Router) -> Self {
        fs::create_dir_all(paths.run_dir()).unwrap();
        let sock = paths.validated_daemon_socket().unwrap();
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, router)
                .with_graceful_shutdown(async {
                    let _ = stop_rx.await;
                })
                .await;
        });
        Self {
            stop_tx: Some(stop_tx),
            handle,
        }
    }

    async fn stop(mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
        let _ = self.handle.await;
    }
}

/// Loopback HTTP server reading full requests by `Content-Length` to verify zero unintended
/// connections before consent/test (§11.5).
struct RecordingLoopbackServer {
    base_url: String,
    hits: Arc<AtomicUsize>,
    bodies: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl RecordingLoopbackServer {
    fn start(response_body: String) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let hits = Arc::new(AtomicUsize::new(0));
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));

        let hits_c = Arc::clone(&hits);
        let bodies_c = Arc::clone(&bodies);
        let stop_c = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            while !stop_c.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let mut reader = BufReader::new(stream.try_clone().unwrap());
                        let mut content_length = 0usize;
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                                break;
                            }
                            if line == "\r\n" || line == "\n" {
                                break;
                            }
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("content-length")
                            {
                                content_length = v.trim().parse().unwrap_or(0);
                            }
                        }
                        let mut body = vec![0u8; content_length];
                        if content_length > 0 {
                            let _ = reader.read_exact(&mut body);
                        }
                        hits_c.fetch_add(1, Ordering::SeqCst);
                        bodies_c
                            .lock()
                            .unwrap()
                            .push(String::from_utf8_lossy(&body).into_owned());
                        let mut writer = stream;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response_body}",
                            response_body.len()
                        );
                        let _ = writer.write_all(resp.as_bytes());
                        let _ = writer.flush();
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            base_url,
            hits,
            bodies,
            stop,
            handle: Some(handle),
        }
    }

    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }

    fn bodies(&self) -> Vec<String> {
        self.bodies.lock().unwrap().clone()
    }
}

impl Drop for RecordingLoopbackServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn engines_json_line(
    claude_eid: &str,
    api_eid: &str,
    claude_assigned: Option<&str>,
    api_key_state: &str,
) -> String {
    serde_json::json!({
        "type": "result",
        "ok": true,
        "config": {
            "state": if claude_assigned.is_some() { "enabled" } else { "off" },
            "reason": null,
            "sources": {
                "claude_code": claude_assigned,
                "codex": null,
                "antigravity": null
            }
        },
        "agents": [
            {
                "kind": "claude-code",
                "detected": "/opt/homebrew/bin/claude",
                "configured": {
                    "name": "claude-code",
                    "program": "/opt/homebrew/bin/claude",
                    "model": "sonnet",
                    "engine_id": claude_eid,
                    "executable": true
                }
            },
            {
                "kind": "codex",
                "detected": null,
                "configured": null
            }
        ],
        "apis": [
            {
                "name": "api",
                "base_url": "https://api.example.com/v1",
                "host": "api.example.com",
                "loopback": false,
                "model": "gpt-5",
                "json_schema": true,
                "key": api_key_state,
                "engine_id": api_eid
            }
        ],
        "invalid_engines": [],
        "all_engine_names": ["claude-code", "api"]
    })
    .to_string()
}

fn sample_reflect_status(claude_eid: &str, rev: i64) -> ReflectStatus {
    ReflectStatus {
        state: ReflectWorkerState::AwaitingConsent,
        consent: None,
        consent_revision: rev,
        sources: vec![ReflectSourceStatus {
            provider: SourceProvider::ClaudeCode,
            engine_name: "claude-code".into(),
            engine_id: claude_eid.into(),
            engine_kind: ReflectEngineKind::ClaudeCode,
            destination: "claude".into(),
            model: "sonnet".into(),
            additional_party: false,
            consented: false,
            consent_mismatch: false,
            pause_reason: None,
            retry_at_ms: None,
        }],
        daily_limit: 20,
        pending_limit: 20,
        reflected_today: 0,
        waiting_sessions: 3,
        waiting_new_sessions: 2,
        waiting_backlog_sessions: 1,
        pending_proposals: 0,
        approved_proposals: 0,
        dismissed_proposals: 0,
        total_proposals: 0,
        approval_rate: None,
        blocked_sessions: 0,
        failed_sessions: 0,
        reload_applied: None,
    }
}

/// §11.5 item 1 & 2: Every reflect mutating/critical operation enforces presence gate across
/// unverified, verified, cancelled, and unavailable — zero RPCs, zero mutating `silt` calls,
/// and zero loopback HTTP connections when unconsented/unverified; Critical operations always
/// re-verify without extending the 5m window.
#[tokio::test]
async fn presence_matrix_blocks_all_mutations_and_critical_ops_never_extend_window() {
    let (_tmp, paths) = short_temp_paths("sbr2p");
    let claude_eid = "1".repeat(64);
    let api_eid = "2".repeat(64);
    let mutating_silt_log = paths.root().join("mut_silt.log");
    let loopback = RecordingLoopbackServer::start("{}".into());
    let engines_line = engines_json_line(&claude_eid, &api_eid, Some("claude-code"), "ready");

    let fake_silt_script = format!(
        r#"#!/bin/sh
if [ "$1" = "reflect" ] && [ "$2" = "engines" ]; then
  printf '%s\n' '{engines_line}'
  exit 0
fi
printf '%s\n' "$*" >> '{log}'
if [ "$1" = "reflect" ] && [ "$2" = "assign" ]; then
  printf '{{"type":"result","ok":true,"source":"claude_code","engine":null,"engine_id":null,"daemon":"reloaded"}}\n'
  exit 0
fi
if [ "$1" = "reflect" ] && [ "$2" = "set-agent" ]; then
  printf '{{"type":"result","ok":true,"agent_kind":"claude-code","agent":{{"name":"claude-code","program":"/opt/homebrew/bin/claude","model":"opus","engine_id":"{new_eid}","executable":true}},"daemon":"reloaded"}}\n'
  exit 0
fi
if [ "$1" = "reflect" ] && [ "$2" = "add-api" ]; then
  cat >/dev/null
  printf '{{"type":"result","ok":true,"api":{{"name":"api-2","base_url":"{loopback_url}","host":"127.0.0.1","loopback":true,"model":"gpt-5","json_schema":false,"key":"ready","engine_id":"{new_eid}"}},"daemon":"reloaded"}}\n'
  exit 0
fi
if [ "$1" = "reflect" ] && [ "$2" = "test" ]; then
  printf '{{"type":"result","ok":true,"engine":"claude-code","engine_id":"{claude_eid}","elapsed_ms":12,"proposals":1,"dropped":0}}\n'
  exit 0
fi
exit 2
"#,
        log = mutating_silt_log.display(),
        loopback_url = loopback.base_url,
        new_eid = "3".repeat(64),
    );
    install_fake_silt(&paths, &fake_silt_script);

    let consent_set_calls = Arc::new(AtomicUsize::new(0));
    let revoke_calls = Arc::new(AtomicUsize::new(0));
    let run_calls = Arc::new(AtomicUsize::new(0));

    let c_set = Arc::clone(&consent_set_calls);
    let c_rev = Arc::clone(&revoke_calls);
    let c_run = Arc::clone(&run_calls);
    let ceid_status = claude_eid.clone();
    let ceid_run = claude_eid.clone();

    let router = Router::new()
        .route("/v1/hello", get(|| async { Json(hello_response()) }))
        .route(
            "/v1/human/access",
            post(|| async {
                Json(AccessPolicy {
                    agent_mode: AgentAccessMode::Full,
                    require_terminal: false,
                    updated_at: 1,
                })
            }),
        )
        .route(
            "/v1/human/reflect",
            post(move |Json(_req): Json<HumanReflectRequest>| {
                let st = sample_reflect_status(&ceid_status, 4);
                async move {
                    Json(HumanReflectResponse {
                        status: st,
                        preview: Some(ReflectConsentPreview::default()),
                    })
                }
            }),
        )
        .route(
            "/v1/human/reflect_consent_set",
            post(move |Json(_req): Json<HumanReflectConsentSetRequest>| {
                c_set.fetch_add(1, Ordering::SeqCst);
                async move {
                    Json(ReflectConsent {
                        revision: 5,
                        granted_at: 9_000,
                        include_backlog: false,
                        sources: Vec::new(),
                        allowed_projects: vec![ProjectId::from_raw("p-1")],
                    })
                }
            }),
        )
        .route(
            "/v1/human/reflect_consent_revoke",
            post(move || {
                c_rev.fetch_add(1, Ordering::SeqCst);
                async {
                    Json(ReflectConsentState {
                        active: None,
                        revision: 6,
                    })
                }
            }),
        )
        .route(
            "/v1/human/reflect_run",
            post(move || {
                c_run.fetch_add(1, Ordering::SeqCst);
                let st = sample_reflect_status(&ceid_run, 4);
                async move {
                    Json(HumanReflectRunResponse {
                        accepted: true,
                        status: st,
                    })
                }
            }),
        );
    let srv = MockServer::start(&paths, router);

    // 1. Cancelled & Unavailable: ZERO mutating silt invocations, ZERO RPC mutations.
    for (outcome, expected_kind) in [
        (PresenceOutcome::Cancelled, AppErrorKind::PresenceCancelled),
        (
            PresenceOutcome::Unavailable,
            AppErrorKind::PresenceUnavailable,
        ),
    ] {
        let presence = Arc::new(ScriptedPresence::always(outcome));
        let clock = Arc::new(MockClock::new(10_000));
        let app = SiltbedApp::with_clock(
            AppConfig::new(paths.clone(), false),
            Arc::clone(&presence) as _,
            clock,
        );

        let e1 = app
            .assign_reflect_source(AssignReflectSourceInput {
                source: ReflectSourceProviderView::ClaudeCode,
                engine_name: None,
                expected_current_engine_name: Some("claude-code".into()),
                expected_current_engine_id: Some(claude_eid.clone()),
                expected_target_engine_id: None,
            })
            .await
            .unwrap_err();
        assert_eq!(e1.kind, expected_kind);

        let e2 = app
            .set_reflect_agent(SetReflectAgentInput {
                kind: ReflectLocalAgentKindView::ClaudeCode,
                model: Some("opus".into()),
                expected_engine_id: Some(claude_eid.clone()),
            })
            .await
            .unwrap_err();
        assert_eq!(e2.kind, expected_kind);

        let e3 = app
            .save_reflect_api(SaveReflectApiInput {
                name: None,
                expected_engine_id: None,
                base_url: loopback.base_url.clone(),
                model: "gpt-5".into(),
                json_schema: false,
                api_key: Some(SecretInput::new("sk-secret-do-not-run".into())),
            })
            .await
            .unwrap_err();
        assert_eq!(e3.kind, expected_kind);

        let e4 = app
            .test_reflect_engine(TestReflectEngineInput {
                engine_name: "claude-code".into(),
                expected_engine_id: claude_eid.clone(),
            })
            .await
            .unwrap_err();
        assert_eq!(e4.kind, expected_kind);

        let e5 = app
            .grant_reflect_consent(GrantReflectConsentInput {
                sources: vec![GrantReflectConsentSourceInput {
                    provider: ReflectSourceProviderView::ClaudeCode,
                    engine_id: claude_eid.clone(),
                }],
                project_ids: vec!["p-1".into()],
                include_backlog: false,
                expected_consent_revision: 4,
            })
            .await
            .unwrap_err();
        assert_eq!(e5.kind, expected_kind);

        let e6 = app.run_reflect_now().await.unwrap_err();
        assert_eq!(e6.kind, expected_kind);

        assert!(
            !mutating_silt_log.exists(),
            "failed presence must never invoke mutating silt commands"
        );
        assert_eq!(consent_set_calls.load(Ordering::SeqCst), 0);
        assert_eq!(run_calls.load(Ordering::SeqCst), 0);
        assert_eq!(loopback.hits(), 0);

        // Tighten `revoke_reflect_consent` ALWAYS succeeds without prompting!
        let calls_before = presence.call_count();
        let rev = app.revoke_reflect_consent().await.unwrap();
        assert_eq!(rev.revision, 6);
        assert_eq!(
            presence.call_count(),
            calls_before,
            "revoke must not prompt presence"
        );
    }

    // 2. Verified window behavior: Mutate ops share 5m window; Critical ops ALWAYS re-verify
    //    and do NOT extend the 5m window!
    let presence = Arc::new(ScriptedPresence::always(PresenceOutcome::Verified));
    let clock = Arc::new(MockClock::new(100_000));
    let app = SiltbedApp::with_clock(
        AppConfig::new(paths.clone(), false),
        Arc::clone(&presence) as _,
        Arc::clone(&clock) as _,
    );

    // First Mutate prompts once (call 1) and opens window until 100_000 + 5m.
    let run_ok = app.run_reflect_now().await.unwrap();
    assert!(run_ok.accepted);
    assert_eq!(presence.call_count(), 1);
    let expires_after_mutate = app.presence_status().expires_at.unwrap();
    assert_eq!(expires_after_mutate, 100_000 + PRESENCE_WINDOW_MS);

    // Advance 60s, run Critical `save_reflect_api` -> MUST prompt (call 2), auto-names `api-2`,
    // makes ZERO HTTP connections, and MUST NOT extend `expires_at`!
    clock.advance(60_000);
    let saved = app
        .save_reflect_api(SaveReflectApiInput {
            name: None,
            expected_engine_id: None,
            base_url: loopback.base_url.clone(),
            model: "gpt-5".into(),
            json_schema: false,
            api_key: Some(SecretInput::new("sk-top-secret-xyz".into())),
        })
        .await
        .unwrap();
    assert_eq!(saved.api.name, "api-2");
    assert_eq!(saved.daemon, DaemonReloadStateView::Reloaded);
    assert_eq!(
        loopback.hits(),
        0,
        "saving API must make zero HTTP connections"
    );
    assert_eq!(loopback.bodies(), Vec::<String>::new());
    assert_eq!(presence.call_count(), 2);
    assert_eq!(
        app.presence_status().expires_at.unwrap(),
        expires_after_mutate,
        "Critical save_reflect_api must not extend 5m presence window"
    );
    let log_text = fs::read_to_string(&mutating_silt_log).unwrap();
    assert!(!log_text.contains("sk-top-secret-xyz"));
    assert!(log_text.contains("api-2"));

    // Run Critical `grant_reflect_consent` -> MUST prompt (call 3) and NOT extend window;
    // prompt must include destination, model, project count, and scope.
    clock.advance(60_000);
    let granted = app
        .grant_reflect_consent(GrantReflectConsentInput {
            sources: vec![GrantReflectConsentSourceInput {
                provider: ReflectSourceProviderView::ClaudeCode,
                engine_id: claude_eid.clone(),
            }],
            project_ids: vec!["p-1".into()],
            include_backlog: true,
            expected_consent_revision: 4,
        })
        .await
        .unwrap();
    assert_eq!(granted.revision, 5);
    assert_eq!(presence.call_count(), 3);
    assert_eq!(
        app.presence_status().expires_at.unwrap(),
        expires_after_mutate,
        "Critical grant_reflect_consent must not extend 5m presence window"
    );
    let consent_prompt = presence.prompts().last().cloned().unwrap();
    assert!(consent_prompt.contains("Claude Code"));
    assert!(consent_prompt.contains("claude"));
    assert!(consent_prompt.contains("sonnet"));
    assert!(consent_prompt.contains("1 个项目"));
    assert!(consent_prompt.contains("包含以前的对话"));

    // Mutate `test_reflect_engine` still inside original 5m window -> reuses verification (still 3).
    let test_res = app
        .test_reflect_engine(TestReflectEngineInput {
            engine_name: "claude-code".into(),
            expected_engine_id: claude_eid.clone(),
        })
        .await
        .unwrap();
    assert_eq!(test_res.proposals, 1);
    assert_eq!(presence.call_count(), 3);

    srv.stop().await;
}

/// §11.5 item 3 & 4: Secret never appears in argv/errors/output; URL with `@`/`?`/`#` rejected
/// before spawning `silt`; consent rejects stale config/revision before & during prompt and
/// rejects `no_egress` projects; revoke works even when `silt` is missing/broken and reports
/// disconnect honestly.
#[tokio::test]
async fn consent_stale_and_no_egress_abort_and_revoke_works_without_silt() {
    let (_tmp, paths) = short_temp_paths("sbr2cs");
    let claude_eid_v1 = "a".repeat(64);
    let claude_eid_v2 = "b".repeat(64);

    // 1. SecretInput Debug redaction & URL with `@`/`?`/`#` rejected before spawning silt.
    let secret = SecretInput::new("sk-never-show-this-key".into());
    assert!(!format!("{secret:?}").contains("sk-never-show-this-key"));

    let silt_invoked = paths.root().join("silt_ran");
    install_fake_silt(
        &paths,
        &format!("#!/bin/sh\ntouch '{}'\nexit 0\n", silt_invoked.display()),
    );
    let app_no_daemon = SiltbedApp::with_clock(
        AppConfig::new(paths.clone(), false),
        Arc::new(ScriptedPresence::always(PresenceOutcome::Verified)),
        Arc::new(MockClock::new(1_000)),
    );
    for bad_url in [
        "https://user:sk-leak@api.example.com/v1",
        "https://api.example.com/v1?api_key=sk-leak",
        "https://api.example.com/v1#sk-leak",
        "http://api.example.com/v1",
    ] {
        let err = app_no_daemon
            .save_reflect_api(SaveReflectApiInput {
                name: None,
                expected_engine_id: None,
                base_url: bad_url.into(),
                model: "m".into(),
                json_schema: false,
                api_key: Some(SecretInput::new("sk-never-show-this-key".into())),
            })
            .await
            .unwrap_err();
        assert_eq!(err.kind, AppErrorKind::InvalidRequest);
        assert!(!err.message.contains("sk-leak"));
        assert!(!err.message.contains("sk-never-show-this-key"));
    }
    assert!(
        !silt_invoked.exists(),
        "bad URLs must be rejected before spawning silt"
    );

    // 2. Revoke when daemon is down reports DaemonUnavailable honestly.
    let down_err = app_no_daemon.revoke_reflect_consent().await.unwrap_err();
    assert_eq!(down_err.kind, AppErrorKind::DaemonUnavailable);

    // 3. Remove `bin/silt` completely; start mock daemon whose engine_id drifts during prompt
    //    and rejects `p-no-egress` on preview!
    let _ = fs::remove_file(paths.root().join("bin/silt"));
    let current_eid = Arc::new(Mutex::new(claude_eid_v1.clone()));
    let consent_set_calls = Arc::new(AtomicUsize::new(0));
    let revoke_calls = Arc::new(AtomicUsize::new(0));

    let eid_for_srv = Arc::clone(&current_eid);
    let set_for_srv = Arc::clone(&consent_set_calls);
    let rev_for_srv = Arc::clone(&revoke_calls);

    let router = Router::new()
        .route("/v1/hello", get(|| async { Json(hello_response()) }))
        .route(
            "/v1/human/reflect",
            post(move |Json(req): Json<HumanReflectRequest>| {
                let eid = eid_for_srv.lock().unwrap().clone();
                async move {
                    if let Some(ref preview) = req.preview
                        && preview
                            .project_ids
                            .as_ref()
                            .is_some_and(|ids| ids.iter().any(|p| p.as_str() == "p-no-egress"))
                    {
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(ErrorEnvelope {
                                error: ErrorBody {
                                    code: "project_no_egress".into(),
                                    message: "project marked no_egress".into(),
                                },
                            }),
                        )
                            .into_response();
                    }
                    let st = sample_reflect_status(&eid, 1);
                    Json(HumanReflectResponse {
                        status: st,
                        preview: Some(ReflectConsentPreview::default()),
                    })
                    .into_response()
                }
            }),
        )
        .route(
            "/v1/human/reflect_consent_set",
            post(move || {
                set_for_srv.fetch_add(1, Ordering::SeqCst);
                async {
                    Json(ReflectConsent {
                        revision: 2,
                        granted_at: 100,
                        include_backlog: false,
                        sources: Vec::new(),
                        allowed_projects: Vec::new(),
                    })
                }
            }),
        )
        .route(
            "/v1/human/reflect_consent_revoke",
            post(move || {
                rev_for_srv.fetch_add(1, Ordering::SeqCst);
                async {
                    Json(ReflectConsentState {
                        active: None,
                        revision: 3,
                    })
                }
            }),
        );
    let srv = MockServer::start(&paths, router);

    // 3a. `no_egress` project rejected BEFORE prompting (0 prompts, 0 consent_set calls).
    let presence = Arc::new(ScriptedPresence::always(PresenceOutcome::Verified));
    let app = SiltbedApp::with_clock(
        AppConfig::new(paths.clone(), false),
        Arc::clone(&presence) as _,
        Arc::new(MockClock::new(5_000)),
    );
    let no_egress_err = app
        .grant_reflect_consent(GrantReflectConsentInput {
            sources: vec![GrantReflectConsentSourceInput {
                provider: ReflectSourceProviderView::ClaudeCode,
                engine_id: claude_eid_v1.clone(),
            }],
            project_ids: vec!["p-no-egress".into()],
            include_backlog: false,
            expected_consent_revision: 1,
        })
        .await
        .unwrap_err();
    assert_eq!(no_egress_err.code.as_deref(), Some("project_no_egress"));
    assert_eq!(presence.call_count(), 0);
    assert_eq!(consent_set_calls.load(Ordering::SeqCst), 0);

    // 3b. Engine config changes WHILE presence dialog is open -> re-read catches drift ->
    //     `settings_changed`, ZERO `reflect_consent_set` calls!
    let (blocking, release_tx) = BlockingPresence::new();
    let app_drift = Arc::new(SiltbedApp::with_clock(
        AppConfig::new(paths.clone(), false),
        Arc::clone(&blocking) as _,
        Arc::new(MockClock::new(5_000)),
    ));
    let app_task = Arc::clone(&app_drift);
    let eid_arg = claude_eid_v1.clone();
    let task = tokio::spawn(async move {
        app_task
            .grant_reflect_consent(GrantReflectConsentInput {
                sources: vec![GrantReflectConsentSourceInput {
                    provider: ReflectSourceProviderView::ClaudeCode,
                    engine_id: eid_arg,
                }],
                project_ids: vec!["p-ok".into()],
                include_backlog: false,
                expected_consent_revision: 1,
            })
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), blocking.wait_entered())
        .await
        .expect("presence prompt entered");
    *current_eid.lock().unwrap() = claude_eid_v2;
    let _ = release_tx.send(PresenceOutcome::Verified);

    let drift_err = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("task finished")
        .unwrap()
        .unwrap_err();
    assert_eq!(drift_err.code.as_deref(), Some("settings_changed"));
    assert_eq!(consent_set_calls.load(Ordering::SeqCst), 0);

    // 3c. Revoke works even with NO `bin/silt` installed at all!
    assert!(!paths.root().join("bin/silt").exists());
    let revoked = app.revoke_reflect_consent().await.unwrap();
    assert_eq!(revoked.revision, 3);
    assert_eq!(revoke_calls.load(Ordering::SeqCst), 1);

    srv.stop().await;
}

/// §11.2 & §11.5: Sample engine test is single-instance (`reflect_test_busy`), cancellable via
/// `cancel_reflect_test` and `shutdown_subprocesses_with_timeout`, kills its entire process
/// group including child processes (zero orphans), and enforces timeout cleanly.
#[tokio::test]
async fn reflect_test_is_single_instance_cancellable_kills_process_group_and_times_out() {
    let (_tmp, paths) = short_temp_paths("sbr2t");
    let claude_eid = "c".repeat(64);
    let engines_line = engines_json_line(&claude_eid, &"d".repeat(64), None, "none");
    let child_pid_file = paths.root().join("grandchild.pid");

    let script = format!(
        r#"#!/bin/sh
if [ "$1" = "reflect" ] && [ "$2" = "engines" ]; then
  printf '%s\n' '{engines_line}'
  exit 0
fi
if [ "$1" = "reflect" ] && [ "$2" = "test" ]; then
  /bin/sleep 30 &
  echo $! > '{pid_file}'
  wait
  exit 0
fi
exit 2
"#,
        pid_file = child_pid_file.display()
    );
    install_fake_silt(&paths, &script);

    let app = Arc::new(SiltbedApp::with_clock(
        AppConfig::new(paths.clone(), false).with_reflect_test_timeout(Duration::from_secs(10)),
        Arc::new(ScriptedPresence::always(PresenceOutcome::Verified)),
        Arc::new(MockClock::new(1_000)),
    ));

    let app1 = Arc::clone(&app);
    let eid1 = claude_eid.clone();
    let t1 = tokio::spawn(async move {
        app1.test_reflect_engine(TestReflectEngineInput {
            engine_name: "claude-code".into(),
            expected_engine_id: eid1,
        })
        .await
    });

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if child_pid_file.exists()
            && !fs::read_to_string(&child_pid_file)
                .unwrap()
                .trim()
                .is_empty()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let grandchild_pid: u32 = fs::read_to_string(&child_pid_file)
        .expect("grandchild pid written")
        .trim()
        .parse()
        .expect("numeric pid");

    assert_eq!(
        app.reflect_test_status(),
        ReflectTestStatusView::Running {
            engine_name: "claude-code".into()
        }
    );

    // Second concurrent test must be rejected immediately with `reflect_test_busy`.
    let busy = app
        .test_reflect_engine(TestReflectEngineInput {
            engine_name: "claude-code".into(),
            expected_engine_id: claude_eid.clone(),
        })
        .await
        .unwrap_err();
    assert_eq!(busy.code.as_deref(), Some("reflect_test_busy"));

    // Cancel via `cancel_reflect_test` -> returns Idle, t1 gets `reflect_test_cancelled`,
    // and grandchild sleep is dead!
    let status_after = app.cancel_reflect_test().await.unwrap();
    assert_eq!(status_after, ReflectTestStatusView::Idle);

    let err1 = tokio::time::timeout(Duration::from_secs(5), t1)
        .await
        .expect("cancelled test exits promptly")
        .unwrap()
        .unwrap_err();
    assert_eq!(err1.code.as_deref(), Some("reflect_test_cancelled"));

    tokio::time::sleep(Duration::from_millis(60)).await;
    let alive = std::process::Command::new("/bin/kill")
        .args(["-0", &grandchild_pid.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    assert!(
        !alive,
        "cancelling reflect test must kill entire process group including grandchild PID {grandchild_pid}"
    );

    // Short timeout test -> kills process group and returns `timeout`.
    let app_short = SiltbedApp::with_clock(
        AppConfig::new(paths.clone(), false).with_reflect_test_timeout(Duration::from_millis(120)),
        Arc::new(ScriptedPresence::always(PresenceOutcome::Verified)),
        Arc::new(MockClock::new(1_000)),
    );
    let _ = fs::remove_file(&child_pid_file);
    let timeout_err = app_short
        .test_reflect_engine(TestReflectEngineInput {
            engine_name: "claude-code".into(),
            expected_engine_id: claude_eid.clone(),
        })
        .await
        .unwrap_err();
    assert_eq!(timeout_err.code.as_deref(), Some("timeout"));
    assert_eq!(app_short.reflect_test_status(), ReflectTestStatusView::Idle);

    // Window close / app exit hook `shutdown_subprocesses_with_timeout` also terminates test
    // and reaps the entire process group (zero orphan grandchildren).
    let _ = fs::remove_file(&child_pid_file);
    let app_exit = Arc::new(SiltbedApp::with_clock(
        AppConfig::new(paths.clone(), false).with_reflect_test_timeout(Duration::from_secs(10)),
        Arc::new(ScriptedPresence::always(PresenceOutcome::Verified)),
        Arc::new(MockClock::new(1_000)),
    ));
    let app_exit_c = Arc::clone(&app_exit);
    let exit_task = tokio::spawn(async move {
        app_exit_c
            .test_reflect_engine(TestReflectEngineInput {
                engine_name: "claude-code".into(),
                expected_engine_id: claude_eid,
            })
            .await
    });
    let wait_start = Instant::now() + Duration::from_secs(5);
    while Instant::now() < wait_start {
        if child_pid_file.exists()
            && !fs::read_to_string(&child_pid_file)
                .unwrap()
                .trim()
                .is_empty()
            && matches!(
                app_exit.reflect_test_status(),
                ReflectTestStatusView::Running { .. }
            )
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let exit_grandchild_pid: u32 = fs::read_to_string(&child_pid_file)
        .expect("exit grandchild pid written")
        .trim()
        .parse()
        .expect("numeric exit pid");
    app_exit
        .shutdown_subprocesses_with_timeout(Duration::from_secs(2))
        .await;
    assert_eq!(app_exit.reflect_test_status(), ReflectTestStatusView::Idle);
    let exit_err = tokio::time::timeout(Duration::from_secs(5), exit_task)
        .await
        .expect("exit shutdown terminates test")
        .unwrap()
        .unwrap_err();
    assert_eq!(exit_err.code.as_deref(), Some("reflect_test_cancelled"));
    tokio::time::sleep(Duration::from_millis(60)).await;
    let exit_alive = std::process::Command::new("/bin/kill")
        .args(["-0", &exit_grandchild_pid.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    assert!(
        !exit_alive,
        "shutdown_subprocesses_with_timeout must reap grandchild PID {exit_grandchild_pid}"
    );
}

/// Freshness & key-safety guard on `assign_reflect_source`, `set_reflect_agent`, and
/// `save_reflect_api`: stale `engine_id` -> `settings_changed` with zero prompts; origin
/// change on existing keyed API without a new key -> `key_required` with zero prompts.
#[tokio::test]
async fn config_edit_rejects_stale_engine_id_and_origin_change_without_key() {
    let (_tmp, paths) = short_temp_paths("sbr2cf");
    let claude_eid = "1".repeat(64);
    let api_eid = "2".repeat(64);
    let engines_line = engines_json_line(&claude_eid, &api_eid, Some("claude-code"), "ready");
    install_fake_silt(
        &paths,
        &format!("#!/bin/sh\nprintf '%s\\n' '{engines_line}'\nexit 0\n"),
    );

    let presence = Arc::new(ScriptedPresence::always(PresenceOutcome::Verified));
    let app = SiltbedApp::with_clock(
        AppConfig::new(paths.clone(), false),
        Arc::clone(&presence) as _,
        Arc::new(MockClock::new(1_000)),
    );

    // Stale `expected_current_engine_id` on assign -> settings_changed, 0 prompts.
    let err1 = app
        .assign_reflect_source(AssignReflectSourceInput {
            source: ReflectSourceProviderView::ClaudeCode,
            engine_name: Some("api".into()),
            expected_current_engine_name: Some("claude-code".into()),
            expected_current_engine_id: Some("9".repeat(64)),
            expected_target_engine_id: Some(api_eid.clone()),
        })
        .await
        .unwrap_err();
    assert_eq!(err1.code.as_deref(), Some("settings_changed"));

    // Stale `expected_engine_id` on set_reflect_agent -> settings_changed, 0 prompts.
    let err2 = app
        .set_reflect_agent(SetReflectAgentInput {
            kind: ReflectLocalAgentKindView::ClaudeCode,
            model: Some("opus".into()),
            expected_engine_id: Some("9".repeat(64)),
        })
        .await
        .unwrap_err();
    assert_eq!(err2.code.as_deref(), Some("settings_changed"));

    // Editing `api` to a different host without a new API key -> `key_required`, 0 prompts.
    let err3 = app
        .save_reflect_api(SaveReflectApiInput {
            name: Some("api".into()),
            expected_engine_id: Some(api_eid),
            base_url: "https://other.example.com/v1".into(),
            model: "gpt-5".into(),
            json_schema: true,
            api_key: None,
        })
        .await
        .unwrap_err();
    assert_eq!(err3.code.as_deref(), Some("key_required"));

    assert_eq!(
        presence.call_count(),
        0,
        "stale or invalid edits must never prompt presence"
    );
}

/// §11.5 item 5: Every pause reason has a Chinese description + preserved `retry_at_ms`;
/// unknown error codes receive the generic explanation with the original code intact.
#[test]
fn every_pause_reason_has_chinese_message_and_unknown_code_keeps_raw_code() {
    let known_codes = [
        "program_missing",
        "program_unsupported",
        "not_logged_in",
        "rate_limited",
        "timeout",
        "exit_failed",
        "bad_output",
        "session_left_behind",
        "session_check_incomplete",
        "http_unauthorized",
        "http_rate_limited",
        "http_rejected",
        "http_server_error",
        "http_redirect",
        "connection_failed",
        "tls_error",
        "bad_response",
        "api_key_missing",
    ];
    for code in known_codes {
        let st = ReflectStatus {
            state: ReflectWorkerState::Paused {
                reason: code.into(),
                retry_at_ms: Some(1_700_000_000_000),
            },
            consent: None,
            consent_revision: 1,
            sources: vec![ReflectSourceStatus {
                provider: SourceProvider::ClaudeCode,
                engine_name: "claude-code".into(),
                engine_id: "e".repeat(64),
                engine_kind: ReflectEngineKind::ClaudeCode,
                destination: "claude".into(),
                model: "sonnet".into(),
                additional_party: false,
                consented: true,
                consent_mismatch: false,
                pause_reason: Some(code.into()),
                retry_at_ms: Some(1_700_000_000_000),
            }],
            daily_limit: 20,
            pending_limit: 20,
            reflected_today: 0,
            waiting_sessions: 0,
            waiting_new_sessions: 0,
            waiting_backlog_sessions: 0,
            pending_proposals: 0,
            approved_proposals: 0,
            dismissed_proposals: 0,
            total_proposals: 0,
            approval_rate: None,
            blocked_sessions: 0,
            failed_sessions: 0,
            reload_applied: None,
        };
        let view = ReflectStatusView::from(st);
        match view.state {
            ReflectWorkerStateView::Paused {
                reason,
                reason_message,
                retry_at_ms,
            } => {
                assert_eq!(reason, code);
                assert!(!reason_message.contains("操作未能完成（错误码："));
                assert_eq!(retry_at_ms, Some(1_700_000_000_000));
            }
            other => panic!("expected Paused, got {other:?}"),
        }
        assert_eq!(
            view.sources[0].pause_reason_message.as_deref(),
            Some(translate_error_code(code).as_str())
        );
        assert_eq!(view.sources[0].retry_at_ms, Some(1_700_000_000_000));
    }

    let unknown = translate_error_code("future_vendor_code_42");
    assert!(unknown.contains("future_vendor_code_42"));
    assert!(unknown.contains("操作未能完成"));
}

/// §11.5 item 7: Content masking (`require_terminal`) blocks `reflect_consent_preview` with zero
/// project names leaked while `reflect_status` & `reflect_engines` stay usable; invisible/BiDi
/// characters in project names, models, and URLs are sanitized.
#[tokio::test]
async fn masked_content_blocks_reflect_preview_and_sanitizes_malicious_names() {
    let (_tmp, paths) = short_temp_paths("sbr2m");
    let claude_eid = "e".repeat(64);
    let engines_line = serde_json::json!({
        "type": "result",
        "ok": true,
        "config": {
            "state": "enabled",
            "reason": null,
            "sources": { "claude_code": "api", "codex": null, "antigravity": null }
        },
        "agents": [
            { "kind": "claude-code", "detected": null, "configured": null },
            { "kind": "codex", "detected": null, "configured": null }
        ],
        "apis": [{
            "name": "api",
            "base_url": "http://127.0.0.1:11434/v1",
            "host": "127.0.0.1",
            "loopback": true,
            "model": "qwen\u{202E}3",
            "json_schema": false,
            "key": "none",
            "engine_id": claude_eid
        }],
        "invalid_engines": [],
        "all_engine_names": ["api"]
    })
    .to_string();
    install_fake_silt(
        &paths,
        &format!("#!/bin/sh\nprintf '%s\\n' '{engines_line}'\nexit 0\n"),
    );

    let eid_srv = claude_eid.clone();
    let router = Router::new()
        .route("/v1/hello", get(|| async { Json(hello_response()) }))
        .route(
            "/v1/human/access",
            post(|| async {
                Json(AccessPolicy {
                    agent_mode: AgentAccessMode::Full,
                    require_terminal: true,
                    updated_at: 1,
                })
            }),
        )
        .route(
            "/v1/human/reflect",
            post(move |Json(req): Json<HumanReflectRequest>| {
                let eid = eid_srv.clone();
                async move {
                    let st = sample_reflect_status(&eid, 1);
                    let preview = req.preview.map(|_| ReflectConsentPreview {
                        sources: vec![ReflectConsentSource {
                            provider: SourceProvider::ClaudeCode,
                            engine_id: eid,
                            engine_kind: ReflectEngineKind::OpenAiCompatible,
                            destination: "127.0.0.1".into(),
                            model: "qwen\u{202E}3".into(),
                        }],
                        additional_party_sources: Vec::new(),
                        resolved_projects: vec![ProjectSummary {
                            project_id: ProjectId::from_raw("p-secret"),
                            name: "<b>Secret\u{202E}Proj</b>".into(),
                            kind: ProjectKind::Repo,
                            merged_into: None,
                            path_aliases: Vec::new(),
                        }],
                        include_backlog: false,
                        sessions: 2,
                        chars: 120,
                        additional_party_projects: Vec::new(),
                    });
                    Json(HumanReflectResponse {
                        status: st,
                        preview,
                    })
                }
            }),
        );
    let srv = MockServer::start(&paths, router);

    let app = SiltbedApp::with_clock(
        AppConfig::new(paths.clone(), false),
        Arc::new(ScriptedPresence::always(PresenceOutcome::Verified)),
        Arc::new(MockClock::new(10_000)),
    );

    // While unverified under `require_terminal = true`:
    // - `reflect_status` and `reflect_engines` stay available and contain NO project names.
    let st = app.reflect_status().await.unwrap();
    assert_eq!(st.consent_revision, 1);
    let eng = app.reflect_engines().await.unwrap();
    assert_eq!(eng.apis[0].model, "qwen3");

    // - `reflect_consent_preview` is blocked with `PresenceRequired` and zero project name leaked.
    let masked = app
        .reflect_consent_preview(ReflectConsentPreviewInput {
            sources: Some(vec![ReflectSourceProviderView::ClaudeCode]),
            project_ids: vec!["p-secret".into()],
            include_backlog: false,
        })
        .await
        .unwrap_err();
    assert_eq!(masked.kind, AppErrorKind::PresenceRequired);
    assert!(!masked.message.contains("Secret"));

    // After unlocking presence, preview succeeds, sanitizes BiDi chars, and reports `all_loopback`.
    let _ = app.verify_presence().await.unwrap();
    let preview = app
        .reflect_consent_preview(ReflectConsentPreviewInput {
            sources: Some(vec![ReflectSourceProviderView::ClaudeCode]),
            project_ids: vec!["p-secret".into()],
            include_backlog: false,
        })
        .await
        .unwrap();
    assert!(preview.all_loopback);
    assert_eq!(preview.projects[0].name, "<b>SecretProj</b>");
    assert!(preview.projects[0].hidden_chars);
    assert_eq!(preview.sources[0].model, "qwen3");

    srv.stop().await;
}

/// §11.2 & §11.5 item 6: `background_only` filter against old daemon (400 `unknown_field`)
/// reports `RouteNotFound` / `daemon_outdated` honestly; `memory_detail` exposes `background`
/// on opened version & history versions; `batch_dismiss` covers real daemon dismiss + mid-flight
/// change (`Skipped`), partial failure, and stop-on-`OutcomeUnknown`.
#[tokio::test]
async fn background_filter_old_daemon_detection_and_batch_dismiss_edge_cases() {
    // Part A: older daemon that rejects `background_only` with 400 `unknown_field`, plus
    // `memory_detail` background propagation.
    {
        let (_tmp, paths) = short_temp_paths("sbr2old");
        let router = Router::new()
            .route("/v1/hello", get(|| async { Json(hello_response()) }))
            .route(
                "/v1/human/access",
                post(|| async {
                    Json(AccessPolicy {
                        agent_mode: AgentAccessMode::Full,
                        require_terminal: false,
                        updated_at: 1,
                    })
                }),
            )
            .route(
                "/v1/human/review",
                post(|Json(val): Json<serde_json::Value>| async move {
                    if val.get("background_only").is_some() {
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(ErrorEnvelope {
                                error: ErrorBody {
                                    code: "unknown_field".into(),
                                    message: "unknown field `background_only`".into(),
                                },
                            }),
                        )
                            .into_response();
                    }
                    Json(HumanReviewResponse {
                        items: Vec::new(),
                        total: 0,
                        next_cursor: None,
                    })
                    .into_response()
                }),
            )
            .route(
                "/v1/human/open",
                post(|Json(_req): Json<HumanOpenRequest>| async {
                    Json(OpenOutcome::Memory(Box::new(MemoryDetail {
                        memory_id: MemoryId::from_raw("m-bg"),
                        scope: Scope::Project,
                        project_id: Some(ProjectId::from_raw("p-1")),
                        lifecycle: Lifecycle::Durable,
                        topic_key: None,
                        head_version_id: VersionId::from_raw("v-bg"),
                        head_state: HeadState::Proposed,
                        effective_version_id: None,
                        effective_basis: None,
                        superseded_by: None,
                        pinned_at: None,
                        archived_at: None,
                        version: VersionDetail {
                            meta: VersionMeta {
                                version_id: VersionId::from_raw("v-bg"),
                                category: Category::Preference,
                                stance: Stance::Affirmed,
                                author_kind: AuthorKind::Agent,
                                recorded_at: 100,
                                valid_from: None,
                                valid_to: None,
                                expires_at: None,
                            },
                            content_hash: [0u8; 32],
                            title: "BG title".into(),
                            body: "BG body".into(),
                            reason: "BG reason".into(),
                            refs: Vec::new(),
                            evidence: Vec::new(),
                        },
                        unverified: true,
                        other_versions: Vec::new(),
                        other_versions_total: 0,
                    })))
                }),
            )
            .route(
                "/v1/human/memory_history",
                post(|Json(_req): Json<HumanMemoryHistoryRequest>| async {
                    Json(MemoryHistoryOutcome::Found(MemoryHistory {
                        memory_id: MemoryId::from_raw("m-bg"),
                        head_version_id: VersionId::from_raw("v-bg"),
                        versions: vec![MemoryVersionProvenance {
                            version_id: VersionId::from_raw("v-bg"),
                            author_kind: AuthorKind::Agent,
                            provider: Some("claude_code".into()),
                            native_session_id: Some("s-1".into()),
                            session_id: None,
                            recorded_at: 100,
                            background: true,
                        }],
                        versions_total: 1,
                        actions: Vec::new(),
                        actions_total: 0,
                        anchor: None,
                        anchor_version_id: None,
                        pending_archive_proposal: None,
                        pending_supersede: None,
                    }))
                }),
            );
        let srv = MockServer::start(&paths, router);
        let app = SiltbedApp::with_clock(
            AppConfig::new(paths.clone(), false),
            Arc::new(ScriptedPresence::always(PresenceOutcome::Verified)),
            Arc::new(MockClock::new(1_000)),
        );

        // Unfiltered still works (omits `background_only`).
        let ok = app
            .list_pending_reviews(ReviewFilterInput::default())
            .await
            .unwrap();
        assert_eq!(ok.total, 0);

        // `background_only: true` surfaces `RouteNotFound` / `daemon_outdated`!
        let err = app
            .list_pending_reviews(ReviewFilterInput {
                background_only: true,
                ..ReviewFilterInput::default()
            })
            .await
            .unwrap_err();
        assert_eq!(err.kind, AppErrorKind::RouteNotFound);
        assert_eq!(err.code.as_deref(), Some("daemon_outdated"));

        // `memory_detail` propagates `background = true` to both `version` and `versions`.
        let det = app
            .memory_detail(MemoryDetailInput {
                memory_id: "m-bg".into(),
                version_id: None,
            })
            .await
            .unwrap();
        let MemoryDetailOutcomeView::Found(d) = det else {
            panic!("expected Found");
        };
        assert!(d.version.background);
        assert!(d.versions[0].background);

        srv.stop().await;
    }

    // Part B: Real daemon E2E for `batch_dismiss` (valid item -> Dismissed; stale item -> Skipped;
    // unverified presence -> zero dismiss).
    {
        let (_tmp, paths) = short_temp_paths("sbr2real");
        let cwd = "/work/r2-app-batch";
        let bound = BoundDaemon::bind_with_config(DaemonConfig::new(paths.clone())).unwrap();
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            bound
                .serve_until(async move {
                    let _ = stop_rx.await;
                })
                .await
                .unwrap();
        });

        let agent = AgentClient::new(paths.clone());
        for (idx, title) in ["Proposal A", "Proposal B"].iter().enumerate() {
            let RememberOutcome::Written { .. } = agent
                .remember(&AgentRememberRequest {
                    context: AgentContext {
                        provider: "claude_code".into(),
                        native_session_id: Some(format!("s-{idx}")),
                        cwd: Some(cwd.into()),
                        git_remote: None,
                        git_common_dir: None,
                        git_branch: None,
                        t3_thread_id: None,
                    },
                    scope: Scope::Project,
                    project: BootstrapProjectSelector::Current,
                    lifecycle: Lifecycle::Durable,
                    topic_key: None,
                    category: Category::Decision,
                    stance: Stance::Affirmed,
                    title: (*title).to_string(),
                    body: format!("Body {idx}"),
                    reason: "agent".into(),
                    quote: None,
                    refs: Vec::new(),
                    confidence: 1.0,
                    memory_id: None,
                    expected_version: None,
                    supersedes_memory_id: None,
                    valid_from: None,
                    valid_to: None,
                    expires_at: None,
                    idempotency_key: None,
                })
                .await
                .unwrap()
            else {
                panic!("expected Written");
            };
        }

        let app = SiltbedApp::with_clock(
            AppConfig::new(paths.clone(), false),
            Arc::new(ScriptedPresence::always(PresenceOutcome::Verified)),
            Arc::new(MockClock::new(30_000)),
        );

        let all = app
            .list_pending_reviews(ReviewFilterInput::default())
            .await
            .unwrap();
        assert_eq!(all.total, 2);

        let item0 = &all.items[0];
        let item1 = &all.items[1];

        // Cancelled & Unavailable presence must block `batch_dismiss` with zero dismisses.
        for (outcome, expected_kind) in [
            (PresenceOutcome::Cancelled, AppErrorKind::PresenceCancelled),
            (
                PresenceOutcome::Unavailable,
                AppErrorKind::PresenceUnavailable,
            ),
        ] {
            let blocked_app = SiltbedApp::with_clock(
                AppConfig::new(paths.clone(), false),
                Arc::new(ScriptedPresence::always(outcome)),
                Arc::new(MockClock::new(30_000)),
            );
            let err = blocked_app
                .batch_dismiss(BatchDismissInput {
                    items: vec![BatchDismissItemInput {
                        memory_id: item0.memory_id.clone(),
                        version_id: item0.head_version_id.clone(),
                        expected_state: ExpectedMemoryStateInput {
                            head_version_id: item0.head_version_id.clone(),
                            head_state: item0.head_state,
                            effective_version_id: item0.effective_version_id.clone(),
                            archive_proposal_review_id: None,
                            pinned: item0.pinned_at.is_some(),
                            archived: false,
                            superseded_by: None,
                            supersede_target: None,
                        },
                    }],
                    reason: None,
                })
                .await
                .unwrap_err();
            assert_eq!(err.kind, expected_kind);
        }
        assert_eq!(
            app.list_pending_reviews(ReviewFilterInput::default())
                .await
                .unwrap()
                .total,
            2,
            "failed presence on batch_dismiss must dismiss zero items"
        );

        let res = app
            .batch_dismiss(BatchDismissInput {
                items: vec![
                    BatchDismissItemInput {
                        memory_id: item0.memory_id.clone(),
                        version_id: item0.head_version_id.clone(),
                        expected_state: ExpectedMemoryStateInput {
                            head_version_id: item0.head_version_id.clone(),
                            head_state: item0.head_state,
                            effective_version_id: item0.effective_version_id.clone(),
                            archive_proposal_review_id: None,
                            pinned: item0.pinned_at.is_some(),
                            archived: false,
                            superseded_by: None,
                            supersede_target: None,
                        },
                    },
                    BatchDismissItemInput {
                        memory_id: item1.memory_id.clone(),
                        version_id: "stale-version-id".into(),
                        expected_state: ExpectedMemoryStateInput {
                            head_version_id: "stale-version-id".into(),
                            head_state: HeadStateView::Proposed,
                            effective_version_id: None,
                            archive_proposal_review_id: None,
                            pinned: false,
                            archived: false,
                            superseded_by: None,
                            supersede_target: None,
                        },
                    },
                ],
                reason: Some("批量驳回测试".into()),
            })
            .await
            .unwrap();
        assert!(!res.stopped_on_unknown);
        assert_eq!(res.results.len(), 2);
        assert!(matches!(
            res.results[0].result,
            BatchDismissItemStatus::Dismissed { .. }
        ));
        assert!(matches!(
            res.results[1].result,
            BatchDismissItemStatus::Skipped {
                reason: BatchDismissSkipReason::StateChanged,
                ..
            }
        ));

        let _ = stop_tx.send(());
        let _ = server.await;
    }

    // Part C: `batch_dismiss` handles partial failure and stops immediately on `OutcomeUnknown`,
    // marking remaining items `NotSubmitted` without sending them!
    {
        let (_tmp, paths) = short_temp_paths("sbr2bu");
        let dismiss_calls = Arc::new(AtomicUsize::new(0));
        let dc = Arc::clone(&dismiss_calls);
        let router = Router::new()
            .route("/v1/hello", get(|| async { Json(hello_response()) }))
            .route(
                "/v1/human/review",
                post(|Json(req): Json<HumanReviewRequest>| async move {
                    let mid = req.memory_id.unwrap_or_else(|| MemoryId::from_raw("m-1"));
                    let vid = VersionId::from_raw(format!("v-{}", mid.as_str()));
                    let item = PendingReviewItem {
                        memory_id: mid,
                        scope: Scope::Project,
                        project_id: Some(ProjectId::from_raw("p-1")),
                        lifecycle: Lifecycle::Durable,
                        topic_key: None,
                        head_version_id: vid,
                        head_state: HeadState::Proposed,
                        head_category: Category::Preference,
                        head_stance: Stance::Affirmed,
                        head_title: "t".into(),
                        head_body: "b".into(),
                        head_reason: "r".into(),
                        head_content_hash: [0u8; 32],
                        head_recorded_at: 100,
                        head_valid_from: None,
                        head_valid_to: None,
                        head_expires_at: None,
                        head_supersedes_memory_id: None,
                        head_provider: Some("claude_code".into()),
                        head_native_session_id: Some("s1".into()),
                        effective_version_id: None,
                        effective_basis: None,
                        effective_detail: None,
                        pinned_at: None,
                        needs_approval: true,
                        pending_archive_proposal: None,
                        pending_supersede: None,
                        head_evidence: Vec::new(),
                        effective_evidence_stale: false,
                        background: true,
                    };
                    Json(HumanReviewResponse {
                        items: vec![item],
                        total: 1,
                        next_cursor: None,
                    })
                }),
            )
            .route(
                "/v1/human/dismiss",
                post(move || {
                    let n = dc.fetch_add(1, Ordering::SeqCst);
                    async move {
                        match n {
                            0 => Json(DismissOutcome::Dismissed {
                                memory_id: MemoryId::from_raw("m-1"),
                                version_id: VersionId::from_raw("v-m-1"),
                                superseded_memories: Vec::new(),
                                commit_seq: 1,
                            })
                            .into_response(),
                            1 => (
                                StatusCode::INTERNAL_SERVER_ERROR,
                                Json(ErrorEnvelope {
                                    error: ErrorBody {
                                        code: "store_corrupt".into(),
                                        message: "partial failure".into(),
                                    },
                                }),
                            )
                                .into_response(),
                            _ => (StatusCode::OK, "not-valid-json").into_response(),
                        }
                    }
                }),
            );
        let srv = MockServer::start(&paths, router);
        let app = SiltbedApp::with_clock(
            AppConfig::new(paths.clone(), false),
            Arc::new(ScriptedPresence::always(PresenceOutcome::Verified)),
            Arc::new(MockClock::new(1_000)),
        );

        let mk = |id: &str| BatchDismissItemInput {
            memory_id: id.into(),
            version_id: format!("v-{id}"),
            expected_state: ExpectedMemoryStateInput {
                head_version_id: format!("v-{id}"),
                head_state: HeadStateView::Proposed,
                effective_version_id: None,
                archive_proposal_review_id: None,
                pinned: false,
                archived: false,
                superseded_by: None,
                supersede_target: None,
            },
        };
        let res = app
            .batch_dismiss(BatchDismissInput {
                items: vec![mk("m-1"), mk("m-2"), mk("m-3"), mk("m-4")],
                reason: None,
            })
            .await
            .unwrap();
        assert!(res.stopped_on_unknown);
        assert_eq!(
            dismiss_calls.load(Ordering::SeqCst),
            3,
            "must not submit m-4"
        );
        assert!(matches!(
            res.results[0].result,
            BatchDismissItemStatus::Dismissed { .. }
        ));
        assert!(matches!(
            res.results[1].result,
            BatchDismissItemStatus::Failed { .. }
        ));
        assert!(matches!(
            res.results[2].result,
            BatchDismissItemStatus::OutcomeUnknown { .. }
        ));
        assert!(matches!(
            res.results[3].result,
            BatchDismissItemStatus::NotSubmitted { .. }
        ));

        srv.stop().await;
    }
}

/// Fix 2: When configured local agent program is missing/non-executable (`executable: false`)
/// and a replacement binary was detected, `set_reflect_agent` with the same model must NOT
/// short-circuit as `Unchanged`; it must verify presence and invoke `silt reflect set-agent`.
/// When `executable: true` and model is unchanged, it still returns `Unchanged` without prompting.
#[tokio::test]
async fn set_reflect_agent_repairs_non_executable_program_instead_of_returning_unchanged() {
    let (_tmp, paths) = short_temp_paths("sbr2fx2");
    let old_eid = "1".repeat(64);
    let new_eid = "2".repeat(64);
    let call_log = paths.root().join("set_agent.log");

    // Case A: configured program is NOT executable, new binary detected at `/new/bin/claude`.
    let broken_engines = serde_json::json!({
        "type": "result",
        "ok": true,
        "config": {
            "state": "enabled",
            "reason": null,
            "sources": { "claude_code": "claude-code", "codex": null, "antigravity": null }
        },
        "agents": [
            {
                "kind": "claude-code",
                "detected": "/new/bin/claude",
                "configured": {
                    "name": "claude-code",
                    "program": "/old/deleted/claude",
                    "model": "sonnet",
                    "engine_id": old_eid,
                    "executable": false
                }
            },
            { "kind": "codex", "detected": null, "configured": null }
        ],
        "apis": [],
        "invalid_engines": [],
        "all_engine_names": ["claude-code"]
    })
    .to_string();

    let script = format!(
        r#"#!/bin/sh
if [ "$1" = "reflect" ] && [ "$2" = "engines" ]; then
  printf '%s\n' '{broken_engines}'
  exit 0
fi
if [ "$1" = "reflect" ] && [ "$2" = "set-agent" ]; then
  printf '%s\n' "$*" >> '{log}'
  printf '{{"type":"result","ok":true,"agent_kind":"claude-code","agent":{{"name":"claude-code","program":"/new/bin/claude","model":"sonnet","engine_id":"{new_eid}","executable":true}},"daemon":"reloaded"}}\n'
  exit 0
fi
exit 2
"#,
        log = call_log.display(),
    );
    install_fake_silt(&paths, &script);

    let presence = Arc::new(ScriptedPresence::always(PresenceOutcome::Verified));
    let app = SiltbedApp::with_clock(
        AppConfig::new(paths.clone(), false),
        Arc::clone(&presence) as _,
        Arc::new(MockClock::new(10_000)),
    );

    let res = app
        .set_reflect_agent(SetReflectAgentInput {
            kind: ReflectLocalAgentKindView::ClaudeCode,
            model: Some("sonnet".into()),
            expected_engine_id: Some(old_eid.clone()),
        })
        .await
        .unwrap();
    assert_eq!(res.daemon, DaemonReloadStateView::Reloaded);
    assert_eq!(res.agent.program, "/new/bin/claude");
    assert!(res.agent.executable);
    assert_eq!(presence.call_count(), 1);
    assert!(call_log.exists(), "must invoke silt reflect set-agent");

    // Case B: configured program IS executable and model is unchanged -> `Unchanged`, 0 prompts.
    let healthy_engines = serde_json::json!({
        "type": "result",
        "ok": true,
        "config": {
            "state": "enabled",
            "reason": null,
            "sources": { "claude_code": "claude-code", "codex": null, "antigravity": null }
        },
        "agents": [
            {
                "kind": "claude-code",
                "detected": "/other/bin/claude",
                "configured": {
                    "name": "claude-code",
                    "program": "/new/bin/claude",
                    "model": "sonnet",
                    "engine_id": new_eid,
                    "executable": true
                }
            },
            { "kind": "codex", "detected": null, "configured": null }
        ],
        "apis": [],
        "invalid_engines": [],
        "all_engine_names": ["claude-code"]
    })
    .to_string();
    install_fake_silt(
        &paths,
        &format!("#!/bin/sh\nprintf '%s\\n' '{healthy_engines}'\nexit 0\n"),
    );

    let presence2 = Arc::new(ScriptedPresence::always(PresenceOutcome::Verified));
    let app2 = SiltbedApp::with_clock(
        AppConfig::new(paths.clone(), false),
        Arc::clone(&presence2) as _,
        Arc::new(MockClock::new(20_000)),
    );
    let unchanged = app2
        .set_reflect_agent(SetReflectAgentInput {
            kind: ReflectLocalAgentKindView::ClaudeCode,
            model: Some("sonnet".into()),
            expected_engine_id: Some(new_eid),
        })
        .await
        .unwrap();
    assert_eq!(unchanged.daemon, DaemonReloadStateView::Unchanged);
    assert_eq!(unchanged.agent.program, "/new/bin/claude");
    assert_eq!(presence2.call_count(), 0);
}

#[tokio::test]
async fn grant_reflect_consent_sends_expected_revision_and_maps_consent_changed() {
    let (_tmp, paths) = short_temp_paths("sbr2rev");
    let claude_eid = "e".repeat(64);
    let captured_rev = Arc::new(std::sync::Mutex::new(None::<i64>));
    let captured_for_srv = Arc::clone(&captured_rev);
    let eid_for_srv = claude_eid.clone();

    let router = Router::new()
        .route("/v1/hello", get(|| async { Json(hello_response()) }))
        .route(
            "/v1/human/reflect",
            post(move |Json(_req): Json<HumanReflectRequest>| {
                let eid = eid_for_srv.clone();
                async move {
                    Json(HumanReflectResponse {
                        status: sample_reflect_status(&eid, 7),
                        preview: None,
                    })
                }
            }),
        )
        .route(
            "/v1/human/reflect_consent_set",
            post(move |Json(req): Json<HumanReflectConsentSetRequest>| {
                *captured_for_srv.lock().unwrap() = Some(req.expected_revision);
                async move {
                    (
                        StatusCode::CONFLICT,
                        Json(serde_json::json!({
                            "error": {
                                "code": "consent_changed",
                                "message": "reflection consent changed before write"
                            }
                        })),
                    )
                }
            }),
        );
    let server = MockServer::start(&paths, router);

    let app = SiltbedApp::with_clock(
        AppConfig::new(paths.clone(), false),
        Arc::new(ScriptedPresence::always(PresenceOutcome::Verified)),
        Arc::new(MockClock::new(50_000)),
    );
    let err = app
        .grant_reflect_consent(GrantReflectConsentInput {
            sources: vec![GrantReflectConsentSourceInput {
                provider: ReflectSourceProviderView::ClaudeCode,
                engine_id: claude_eid,
            }],
            project_ids: vec!["p-1".into()],
            include_backlog: false,
            expected_consent_revision: 7,
        })
        .await
        .unwrap_err();
    assert_eq!(*captured_rev.lock().unwrap(), Some(7));
    assert_eq!(err.kind, AppErrorKind::DaemonError);
    assert_eq!(err.code.as_deref(), Some("settings_changed"));

    server.stop().await;
}

#[tokio::test]
async fn save_reflect_api_propagates_old_key_retained_and_auto_naming_is_ascii_ci() {
    let (_tmp, paths) = short_temp_paths("sbr2rot");
    let old_eid = "f".repeat(64);
    let new_eid = "1".repeat(64);
    let args_log = paths.root().join("args.log");

    // Existing uppercase `API` engine should force new auto-named engine to `api-2`.
    let engines_with_upper = serde_json::json!({
        "type": "result",
        "ok": true,
        "config": {
            "state": "off",
            "reason": null,
            "sources": { "claude_code": null, "codex": null, "antigravity": null }
        },
        "agents": [
            { "kind": "claude-code", "detected": null, "configured": null },
            { "kind": "codex", "detected": null, "configured": null }
        ],
        "apis": [
            {
                "name": "API",
                "base_url": "https://old.example/v1",
                "host": "old.example",
                "loopback": false,
                "model": "gpt-5",
                "json_schema": false,
                "engine_id": old_eid,
                "key": "ready"
            }
        ],
        "invalid_engines": [],
        "all_engine_names": ["API"]
    })
    .to_string();

    let add_ok_retained = serde_json::json!({
        "type": "result",
        "ok": true,
        "api": {
            "name": "API",
            "base_url": "https://new.example/v1",
            "host": "new.example",
            "loopback": false,
            "model": "gpt-5",
            "json_schema": false,
            "engine_id": new_eid,
            "key": "ready"
        },
        "daemon": "failed",
        "old_key_retained": true
    })
    .to_string();

    let add_ok_new = serde_json::json!({
        "type": "result",
        "ok": true,
        "api": {
            "name": "api-2",
            "base_url": "https://fresh.example/v1",
            "host": "fresh.example",
            "loopback": false,
            "model": "gpt-5",
            "json_schema": false,
            "engine_id": new_eid,
            "key": "ready"
        },
        "daemon": "not_running",
        "old_key_retained": false
    })
    .to_string();

    install_fake_silt(
        &paths,
        &format!(
            r#"#!/bin/sh
if [ "$2" = "engines" ]; then
    printf '%s\n' '{engines_with_upper}'
    exit 0
fi
if [ "$2" = "add-api" ]; then
    cat >/dev/null
    printf '%s\n' "$*" >> '{log}'
    case "$*" in
        *"--replace"*) printf '%s\n' '{add_ok_retained}' ;;
        *) printf '%s\n' '{add_ok_new}' ;;
    esac
    exit 0
fi
exit 2
"#,
            log = args_log.display()
        ),
    );

    let app = SiltbedApp::with_clock(
        AppConfig::new(paths.clone(), false),
        Arc::new(ScriptedPresence::always(PresenceOutcome::Verified)),
        Arc::new(MockClock::new(60_000)),
    );

    // 1. Auto-named creation skips `API` (ASCII case-insensitive) and requests `api-2`.
    let created = app
        .save_reflect_api(SaveReflectApiInput {
            name: None,
            expected_engine_id: None,
            base_url: "https://fresh.example/v1".into(),
            model: "gpt-5".into(),
            json_schema: false,
            api_key: Some(SecretInput::new("sk-new".into())),
        })
        .await
        .unwrap();
    assert_eq!(created.api.name, "api-2");
    assert!(!created.old_key_retained);
    let logged = fs::read_to_string(&args_log).unwrap();
    assert!(
        logged.contains("-- api-2"),
        "expected auto-named engine `api-2`, got {logged}"
    );

    // 2. Replacing on a new origin propagates `old_key_retained: true`.
    let replaced = app
        .save_reflect_api(SaveReflectApiInput {
            name: Some("API".into()),
            expected_engine_id: Some(old_eid),
            base_url: "https://new.example/v1".into(),
            model: "gpt-5".into(),
            json_schema: false,
            api_key: Some(SecretInput::new("sk-rotated".into())),
        })
        .await
        .unwrap();
    assert_eq!(replaced.daemon, DaemonReloadStateView::Failed);
    assert!(replaced.old_key_retained);
}

#[tokio::test]
async fn review_cancel_during_preflight() {
    let (_tmp, paths) = short_temp_paths("sbr2pre");
    let eid = "c".repeat(64);
    let engines = engines_json_line(&eid, &"d".repeat(64), Some("claude-code"), "none");
    let root = paths.root();
    install_fake_silt(
        &paths,
        &format!(
            r#"#!/bin/sh
cd '{}'
if [ "$2" = "engines" ]; then
    touch preparing
    sleep 0.4
    printf '%s\n' '{engines}'
    exit 0
fi
if [ "$2" = "test" ]; then
    touch started
    exit 2
fi
exit 2
"#,
            root.display()
        ),
    );
    let app = Arc::new(SiltbedApp::with_clock(
        AppConfig::new(paths.clone(), false),
        Arc::new(ScriptedPresence::always(PresenceOutcome::Verified)),
        Arc::new(MockClock::new(1_000)),
    ));
    let client = Arc::clone(&app);
    let eid_first = eid.clone();
    let task = tokio::spawn(async move {
        client
            .test_reflect_engine(TestReflectEngineInput {
                engine_name: "claude-code".into(),
                expected_engine_id: eid_first,
            })
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while !root.join("preparing").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    // Already registered while reading config: status is Running and a second test gets busy.
    assert_eq!(
        app.reflect_test_status(),
        ReflectTestStatusView::Running {
            engine_name: "claude-code".into()
        }
    );
    let busy = app
        .test_reflect_engine(TestReflectEngineInput {
            engine_name: "claude-code".into(),
            expected_engine_id: eid,
        })
        .await
        .unwrap_err();
    assert_eq!(busy.code.as_deref(), Some("reflect_test_busy"));

    assert_eq!(
        app.cancel_reflect_test().await.unwrap(),
        ReflectTestStatusView::Idle
    );
    let err = task.await.unwrap().unwrap_err();
    assert_eq!(err.code.as_deref(), Some("reflect_test_cancelled"));
    assert!(
        !root.join("started").exists(),
        "test started after cancel returned Idle"
    );
}

#[tokio::test]
async fn cancel_during_presence_voids_answer_and_never_starts_test() {
    let (_tmp, paths) = short_temp_paths("sbr2cpr");
    let eid = "c".repeat(64);
    let engines = engines_json_line(&eid, &"d".repeat(64), Some("claude-code"), "none");
    let root = paths.root();
    install_fake_silt(
        &paths,
        &format!(
            r#"#!/bin/sh
cd '{}'
if [ "$2" = "engines" ]; then
    printf '%s\n' '{engines}'
    exit 0
fi
if [ "$2" = "test" ]; then
    touch started
    exit 2
fi
exit 2
"#,
            root.display()
        ),
    );
    let (blocking, release_tx) = BlockingPresence::new();
    let app = Arc::new(SiltbedApp::with_clock(
        AppConfig::new(paths.clone(), false),
        Arc::clone(&blocking) as _,
        Arc::new(MockClock::new(1_000)),
    ));
    let client = Arc::clone(&app);
    let task = tokio::spawn(async move {
        client
            .test_reflect_engine(TestReflectEngineInput {
                engine_name: "claude-code".into(),
                expected_engine_id: eid,
            })
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), blocking.wait_entered())
        .await
        .expect("presence prompt entered");
    assert_eq!(
        app.reflect_test_status(),
        ReflectTestStatusView::Running {
            engine_name: "claude-code".into()
        }
    );

    assert_eq!(
        app.cancel_reflect_test().await.unwrap(),
        ReflectTestStatusView::Idle
    );
    let err = task.await.unwrap().unwrap_err();
    assert_eq!(err.code.as_deref(), Some("reflect_test_cancelled"));

    // Late Verified answer from the prompt window must be discarded (receiver already dropped),
    // leaving presence unverified and never spawning `silt reflect test`.
    let _ = release_tx.send(PresenceOutcome::Verified);
    assert!(!app.presence_status().verified);
    assert!(!root.join("started").exists());

    // Pause (`end_verification`) or close/exit (`shutdown_subprocesses_with_timeout`) during
    // presence or preflight also cancels cleanly without starting `silt reflect test`.
    let (blocking2, release_tx2) = BlockingPresence::new();
    let app2 = Arc::new(SiltbedApp::with_clock(
        AppConfig::new(paths.clone(), false),
        Arc::clone(&blocking2) as _,
        Arc::new(MockClock::new(2_000)),
    ));
    let client2 = Arc::clone(&app2);
    let task2 = tokio::spawn(async move {
        client2
            .test_reflect_engine(TestReflectEngineInput {
                engine_name: "claude-code".into(),
                expected_engine_id: "c".repeat(64),
            })
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), blocking2.wait_entered())
        .await
        .expect("second presence prompt entered");
    app2.shutdown_subprocesses_with_timeout(Duration::from_secs(2))
        .await;
    assert_eq!(app2.reflect_test_status(), ReflectTestStatusView::Idle);
    let err2 = task2.await.unwrap().unwrap_err();
    assert_eq!(err2.code.as_deref(), Some("reflect_test_cancelled"));
    let _ = release_tx2.send(PresenceOutcome::Verified);
    assert!(!app2.presence_status().verified);
    assert!(!root.join("started").exists());
}

#[tokio::test]
async fn grant_reflect_consent_revalidates_projects_after_presence() {
    let (_tmp, paths) = short_temp_paths("sbr2prj");
    let claude_eid = "a".repeat(64);
    let consent_set_calls = Arc::new(AtomicUsize::new(0));
    let blocked = Arc::new(AtomicBool::new(false));

    let eid_for_srv = claude_eid.clone();
    let set_for_srv = Arc::clone(&consent_set_calls);
    let blocked_for_srv = Arc::clone(&blocked);

    let router = Router::new()
        .route("/v1/hello", get(|| async { Json(hello_response()) }))
        .route(
            "/v1/human/reflect",
            post(move |Json(req): Json<HumanReflectRequest>| {
                let eid = eid_for_srv.clone();
                let denied = blocked_for_srv.load(Ordering::SeqCst);
                async move {
                    if let Some(ref preview) = req.preview
                        && preview.project_ids.as_ref().is_some_and(|_| denied)
                    {
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(ErrorEnvelope {
                                error: ErrorBody {
                                    code: "project_no_egress".into(),
                                    message: "project marked no_egress".into(),
                                },
                            }),
                        )
                            .into_response();
                    }
                    let st = sample_reflect_status(&eid, 1);
                    Json(HumanReflectResponse {
                        status: st,
                        preview: Some(ReflectConsentPreview::default()),
                    })
                    .into_response()
                }
            }),
        )
        .route(
            "/v1/human/reflect_consent_set",
            post(move || {
                set_for_srv.fetch_add(1, Ordering::SeqCst);
                async {
                    Json(ReflectConsent {
                        revision: 2,
                        granted_at: 100,
                        include_backlog: false,
                        sources: Vec::new(),
                        allowed_projects: Vec::new(),
                    })
                }
            }),
        );
    let srv = MockServer::start(&paths, router);

    let (blocking, release_tx) = BlockingPresence::new();
    let app = Arc::new(SiltbedApp::with_clock(
        AppConfig::new(paths.clone(), false),
        Arc::clone(&blocking) as _,
        Arc::new(MockClock::new(5_000)),
    ));
    let app_task = Arc::clone(&app);
    let eid_arg = claude_eid.clone();
    let task = tokio::spawn(async move {
        app_task
            .grant_reflect_consent(GrantReflectConsentInput {
                sources: vec![GrantReflectConsentSourceInput {
                    provider: ReflectSourceProviderView::ClaudeCode,
                    engine_id: eid_arg,
                }],
                project_ids: vec!["p-ok".into()],
                include_backlog: false,
                expected_consent_revision: 1,
            })
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), blocking.wait_entered())
        .await
        .expect("presence prompt entered");
    // Project flips to `no_egress` while the presence dialog is open.
    blocked.store(true, Ordering::SeqCst);
    let _ = release_tx.send(PresenceOutcome::Verified);

    let err = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("task finished")
        .unwrap()
        .unwrap_err();
    assert_eq!(err.code.as_deref(), Some("project_no_egress"));
    assert_eq!(consent_set_calls.load(Ordering::SeqCst), 0);

    srv.stop().await;
}
