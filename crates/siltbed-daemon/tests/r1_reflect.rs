#![cfg(unix)]
#![allow(clippy::too_many_lines, clippy::similar_names)]

//! End-to-end daemon tests for background reflection (`docs/REFLECT_PLAN.md` §10.4–§10.7):
//! - Zero-process / zero-connection enforcement across all 6 gate conditions
//! - In-flight cancellation & interleaving (revoke, purge session/project/memory, `no_egress`,
//!   `human_only`, archive target, daemon shutdown with subprocess & hung HTTP server)
//! - Failure rules (`bad_output`/`exit_failed` per-session skip -> 3 sessions pause; immediate
//!   engine pause with 10m..6h exponential backoff & `retry_after`; per-engine isolation)
//! - Injected-clock pause expiry, 2h quiet period, daily limit persistence across restart & local
//!   midnight reset, and `reflect_run` early unpause (without bypassing limits/consent)
//! - Multi-chunk sessions (all-or-nothing atomic write, session-wide 5-proposal cap)
//! - Real `ConfiguredReflectEngine` E2E with fake executable script + loopback HTTP server
//!   recording every received byte (zero unapproved projects, T3 additions, pastes, or secrets;
//!   zero content in argv/env; zero leftover processes; stale `run/reflect/r-*` startup cleanup)
//! - Concurrency: collection (`scan`), search (`recall`), and write (`remember`) proceed promptly
//!   while reflection waits on a slow model
//! - Collector ignore -> `session_left_behind` pauses only the leaking engine
//! - RPC validation: unknown fields rejected, `reflect_engine_mismatch`, preview stats & additional
//!   party reporting, `human_only` revoke allowed, and Agent/MCP isolation

use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::json;
use siltbed_adapters::VendorHomes;
use siltbed_api::agent::AgentClient;
use siltbed_core::api::agent::{AgentContext, AgentRecallRequest, AgentRememberRequest};
use siltbed_core::api::human::{
    HumanAccessSetRequest, HumanArchiveRequest, HumanPurgePlanRequest, HumanPurgeRequest,
    HumanReflectConsentSetRequest, HumanReflectConsentSetSource, HumanReflectPreviewRequest,
    HumanReflectRequest, HumanReviewRequest, ReflectWorkerState,
};
use siltbed_core::api::memory::RememberOutcome;
use siltbed_core::api::purge::{PurgePlanOutcome, PurgeTarget};
use siltbed_core::api::rpc::{BootstrapProjectSelector, ReadProjectSelector};
use siltbed_core::ids::{MemoryId, ProjectId, SessionId};
use siltbed_core::ingest::{NormalizedEvent, SourceCursor, derive_session_id};
use siltbed_core::model::{
    AgentAccessMode, AuthorKind, Category, Lifecycle, OriginKind, QuotedSpan, Scope,
    SourceProvider, Stance, TranscriptRole,
};
use siltbed_core::paths::SiltbedPaths;
use siltbed_core::recall::RecallLayer;
use siltbed_core::reflect::{
    REFLECT_DAILY_SESSION_LIMIT, REFLECT_MAX_PROPOSALS_PER_SESSION, REFLECT_PENDING_PROPOSAL_LIMIT,
    REFLECT_QUIET_MS, ReflectConsentSetRequest, ReflectConsentSource, ReflectEngineKind,
    ReflectMaterialOutcome, ReflectMaterialRequest, ReflectProposalInput,
    WriteReflectProposalsOutcome, WriteReflectProposalsRequest, compute_reflect_engine_id,
};
use siltbed_daemon::{BoundDaemon, DaemonConfig, ReflectEngineFactory};
use siltbed_human_api::HumanClient;
use siltbed_reflect::error::ReflectError;
use siltbed_reflect::{ReflectEngine, ReflectRuntimePaths};
use siltbed_rpc::{ApiError, routes};
use siltbed_store::{EnsureProjectOutcome, IngestBatch, ProjectIdentity, SessionInput, TruthStore};
use tempfile::TempDir;
use tokio::sync::oneshot;

const WAIT_TIMEOUT: Duration = Duration::from_secs(10);

fn short_temp_paths(prefix: &str) -> (TempDir, SiltbedPaths) {
    let dir = tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in("/tmp")
        .expect("create short /tmp dir for macOS UDS limit");
    let paths = SiltbedPaths::from_root(dir.path().join("s"));
    (dir, paths)
}

fn write_config(paths: &SiltbedPaths, toml: &str) {
    fs::create_dir_all(paths.root()).unwrap();
    fs::write(paths.config_file(), toml).unwrap();
}

fn claude_and_codex_config(claude_prog: &str, codex_prog: &str) -> String {
    format!(
        r#"version = 1

[reflect]
claude_code = "claude"
codex = "codex"

[reflect.engines.claude]
kind = "claude-code"
program = "{claude_prog}"
model = "sonnet"

[reflect.engines.codex]
kind = "codex"
program = "{codex_prog}"
"#
    )
}

struct RunningDaemon {
    shutdown_tx: Option<oneshot::Sender<()>>,
    server: tokio::task::JoinHandle<()>,
    human: HumanClient,
    agent: AgentClient,
}

impl RunningDaemon {
    async fn start(config: DaemonConfig) -> Self {
        let paths = config.paths.clone();
        let bound = BoundDaemon::bind_with_config(config).unwrap();
        let (tx, rx) = oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            bound
                .serve_until(async move {
                    let _ = rx.await;
                })
                .await
                .unwrap();
        });
        let human = HumanClient::new(paths.clone());
        let agent = AgentClient::new(paths);
        wait_until("daemon hello ready", || async {
            human.hello().await.is_ok()
        })
        .await;
        Self {
            shutdown_tx: Some(tx),
            server,
            human,
            agent,
        }
    }

    async fn stop(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        tokio::time::timeout(WAIT_TIMEOUT, self.server)
            .await
            .expect("daemon shutdown timed out")
            .unwrap();
    }
}

type SeedUserMessage<'a> = (&'a str, i64, &'a str, Vec<QuotedSpan>, Vec<QuotedSpan>);

fn seed_project_and_session(
    truth: &mut TruthStore,
    cwd: &str,
    provider: &str,
    native_session_id: &str,
    user_messages: &[SeedUserMessage<'_>],
    now_ms: i64,
) -> (ProjectId, SessionId) {
    let EnsureProjectOutcome::Resolved(proj) = truth
        .ensure_project(
            &ProjectIdentity {
                cwd: Some(cwd.to_owned()),
                ..ProjectIdentity::default()
            },
            now_ms,
        )
        .unwrap()
    else {
        panic!("expected resolved project");
    };
    let last_at = user_messages.iter().map(|m| m.1).max().unwrap_or(now_ms);
    let events: Vec<NormalizedEvent> = user_messages
        .iter()
        .enumerate()
        .map(|(idx, (dk, ts, text, q_spans, t3_spans))| NormalizedEvent {
            provider: provider.to_owned(),
            native_session_id: native_session_id.to_owned(),
            native_event_id: Some((*dk).to_owned()),
            dedupe_key: (*dk).to_owned(),
            ordinal: i64::try_from(idx).unwrap(),
            role: TranscriptRole::User,
            author_kind: AuthorKind::Human,
            origin_kind: OriginKind::Direct,
            author_basis: if t3_spans.is_empty() {
                "user_message".to_owned()
            } else {
                "t3_user".to_owned()
            },
            text: (*text).to_owned(),
            actions: Vec::new(),
            quoted_spans: q_spans.clone(),
            t3_quoted_spans: t3_spans.clone(),
            vendor_meta: serde_json::Value::Null,
            occurred_at: Some(*ts),
            parser_version: 1,
            author_rule_version: 1,
        })
        .collect();
    let batch = IngestBatch {
        provider: provider.to_owned(),
        locator: format!("/synthetic/{provider}/{native_session_id}.jsonl"),
        expected_cursor: None,
        next_cursor: SourceCursor {
            byte_offset: 128,
            item: 0,
        },
        fingerprint: None,
        parser_version: 1,
        author_rule_version: 1,
        file: None,
        reread: false,
        sessions: vec![SessionInput {
            native_session_id: native_session_id.to_owned(),
            parent_native_session_id: None,
            parent_from_t3: false,
            project_id: Some(proj.project_id.clone()),
            title: None,
            cwd: Some(cwd.to_owned()),
            vendor_meta: None,
            started_at: Some(last_at),
            last_event_at: Some(last_at),
        }],
        events,
        issues: Vec::new(),
    };
    truth.ingest_batch(&batch, now_ms).unwrap();
    let session_id = derive_session_id(provider, native_session_id);
    (proj.project_id, session_id)
}

async fn wait_until<F, Fut>(desc: &str, mut pred: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = Instant::now() + WAIT_TIMEOUT;
    loop {
        if pred().await {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for: {desc}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

type MockHandler =
    Arc<dyn Fn(&str, &str, &AtomicBool) -> Result<String, ReflectError> + Send + Sync>;

struct MockEngine {
    engine_name: String,
    calls: Arc<AtomicUsize>,
    handler: MockHandler,
}

impl ReflectEngine for MockEngine {
    fn complete_with_cancel(
        &self,
        prompt: &str,
        _schema: &serde_json::Value,
        _deadline: Instant,
        cancel: &Arc<AtomicBool>,
    ) -> Result<String, ReflectError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        (self.handler)(&self.engine_name, prompt, cancel)
    }
}

fn mock_factory(calls: Arc<AtomicUsize>, handler: MockHandler) -> ReflectEngineFactory {
    Arc::new(move |cfg, _runtime: &ReflectRuntimePaths| {
        Arc::new(MockEngine {
            engine_name: cfg.name().to_owned(),
            calls: Arc::clone(&calls),
            handler: Arc::clone(&handler),
        })
    })
}

fn read_full_http_request(stream: &mut TcpStream) -> (String, Option<usize>, usize) {
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut req_buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let mut content_len = None;
    let mut chunked = false;
    let mut header_end = None;
    loop {
        match stream.read(&mut tmp) {
            Ok(0) => break,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => panic!("fake HTTP server read failed: {e}"),
            Ok(n) => {
                req_buf.extend_from_slice(&tmp[..n]);
                if header_end.is_none()
                    && let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    header_end = Some(pos + 4);
                    let hdr = String::from_utf8_lossy(&req_buf[..pos]);
                    for line in hdr.lines() {
                        if let Some((k, v)) = line.split_once(':') {
                            if k.eq_ignore_ascii_case("content-length") {
                                content_len = v.trim().parse::<usize>().ok();
                            } else if k.eq_ignore_ascii_case("transfer-encoding")
                                && v.to_ascii_lowercase().contains("chunked")
                            {
                                chunked = true;
                            }
                        }
                    }
                }
                if let Some(hend) = header_end {
                    if let Some(clen) = content_len {
                        if req_buf.len() >= hend + clen {
                            break;
                        }
                    } else if chunked {
                        if req_buf[hend..].windows(5).any(|w| w == b"0\r\n\r\n") {
                            break;
                        }
                    } else {
                        break;
                    }
                }
            }
        }
    }
    let hend = header_end.expect("fake HTTP server did not receive full HTTP headers");
    let body_len = req_buf.len().saturating_sub(hend);
    if let Some(clen) = content_len {
        assert_eq!(
            body_len, clen,
            "fake HTTP server read truncated body: got {body_len}, declared Content-Length {clen}"
        );
    }
    (
        String::from_utf8_lossy(&req_buf).into_owned(),
        content_len,
        body_len,
    )
}

fn read_pid_file(path: &Path) -> Option<u32> {
    let raw = fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    trimmed.parse::<u32>().ok()
}

fn write_fake_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, format!("#!/bin/sh\nset -eu\n{body}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    path
}

fn sqlite3_exec(db_path: &Path, sql: &str) {
    let output = Command::new("sqlite3")
        .args(["-cmd", ".timeout 5000"])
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

fn sqlite3_scalar_i64(db_path: &Path, sql: &str) -> i64 {
    let output = Command::new("sqlite3")
        .args(["-cmd", ".timeout 5000"])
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
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<i64>()
        .expect("parse sqlite3 integer result")
}

async fn raw_uds_post(socket: &Path, path: &str, body: &str) -> (u16, String) {
    let socket = socket.to_path_buf();
    let path = path.to_owned();
    let body = body.to_owned();
    tokio::task::spawn_blocking(move || {
        let mut stream = std::os::unix::net::UnixStream::connect(&socket)
            .expect("connect daemon UDS");
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        let req = format!(
            "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(req.as_bytes()).unwrap();
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).unwrap();
        let raw = String::from_utf8_lossy(&buf).into_owned();
        let status = raw
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|code| code.parse::<u16>().ok())
            .expect("parse HTTP status line");
        let resp_body = raw
            .split_once("\r\n\r\n")
            .map_or_else(String::new, |(_, b)| b.to_owned());
        (status, resp_body)
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn r1_zero_processes_and_connections_across_all_six_gate_conditions() {
    let (_tmp, paths) = short_temp_paths("sbr1g6");
    let now_base: i64 = 1_760_000_000_000;
    let clock = Arc::new(AtomicI64::new(now_base));
    let clock_fn: Arc<dyn Fn() -> i64 + Send + Sync> = {
        let c = Arc::clone(&clock);
        Arc::new(move || c.load(Ordering::SeqCst))
    };
    let calls = Arc::new(AtomicUsize::new(0));
    let factory = mock_factory(
        Arc::clone(&calls),
        Arc::new(|_, _, _| Ok(r#"{"items":[]}"#.to_owned())),
    );

    // Seed an eligible quiet session before starting daemon.
    let proj_id = {
        let mut truth = TruthStore::open_or_init_at(&paths, now_base).unwrap();
        let (pid, _) = seed_project_and_session(
            &mut truth,
            "/work/g6",
            "claude_code",
            "nat-g6-1",
            &[(
                "dk-g6-1",
                now_base - REFLECT_QUIET_MS - 60_000,
                "Always reply in concise Chinese.",
                vec![],
                vec![],
            )],
            now_base,
        );
        pid
    };

    // 1. Unconfigured -> Off, 0 calls.
    let daemon = RunningDaemon::start(
        DaemonConfig::new(paths.clone())
            .with_clock(clock_fn.clone())
            .with_reflect_engine_factory(Arc::clone(&factory)),
    )
    .await;
    let st = daemon
        .human
        .reflect(&HumanReflectRequest::default())
        .await
        .unwrap()
        .status;
    assert_eq!(st.state, ReflectWorkerState::Off);
    assert!(!daemon.human.reflect_run().await.unwrap().accepted);
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // 2. Configured, NO consent -> AwaitingConsent, 0 calls.
    write_config(
        &paths,
        &claude_and_codex_config("/opt/fake/claude", "/opt/fake/codex"),
    );
    let st = daemon.human.reflect_reload().await.unwrap();
    assert_eq!(st.state, ReflectWorkerState::AwaitingConsent);
    assert_eq!(st.reload_applied, Some(true));
    assert!(!daemon.human.reflect_run().await.unwrap().accepted);
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // 3. Consented `engine_id` does NOT match current config -> ConsentMismatch, 0 calls.
    let initial_eid =
        compute_reflect_engine_id(ReflectEngineKind::ClaudeCode, "/opt/fake/claude", "sonnet");
    daemon
        .human
        .reflect_consent_set(&HumanReflectConsentSetRequest {
            sources: vec![HumanReflectConsentSetSource {
                provider: SourceProvider::ClaudeCode,
                engine_id: initial_eid,
            }],
            project_ids: vec![proj_id.clone()],
            include_backlog: true,
            expected_revision: 0,
        })
        .await
        .unwrap();
    // Immediately switch config to a different model -> ConsentMismatch!
    write_config(
        &paths,
        r#"version = 1
[reflect]
claude_code = "claude"
[reflect.engines.claude]
kind = "claude-code"
program = "/opt/fake/claude"
model = "opus"
"#,
    );
    let st = daemon.human.reflect_reload().await.unwrap();
    assert_eq!(st.state, ReflectWorkerState::ConsentMismatch);
    assert_eq!(st.reload_applied, Some(true));
    // Reset call count (if the brief window between set and reload ran anything) and confirm
    // `reflect_run` triggers ZERO calls under ConsentMismatch.
    let before = calls.load(Ordering::SeqCst);
    assert!(!daemon.human.reflect_run().await.unwrap().accepted);
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(calls.load(Ordering::SeqCst), before);

    // 4. `human_only` mode -> HumanOnly, 0 calls; also verify revoke works under `human_only`!
    let opus_eid =
        compute_reflect_engine_id(ReflectEngineKind::ClaudeCode, "/opt/fake/claude", "opus");
    daemon
        .human
        .access_set(&HumanAccessSetRequest {
            agent_mode: Some(AgentAccessMode::HumanOnly),
            require_terminal: None,
        })
        .await
        .unwrap();
    daemon
        .human
        .reflect_consent_set(&HumanReflectConsentSetRequest {
            sources: vec![HumanReflectConsentSetSource {
                provider: SourceProvider::ClaudeCode,
                engine_id: opus_eid.clone(),
            }],
            project_ids: vec![proj_id.clone()],
            include_backlog: true,
            expected_revision: 1,
        })
        .await
        .unwrap();
    let before = calls.load(Ordering::SeqCst);
    let st = daemon
        .human
        .reflect(&HumanReflectRequest::default())
        .await
        .unwrap()
        .status;
    assert_eq!(st.state, ReflectWorkerState::HumanOnly);
    assert!(!daemon.human.reflect_run().await.unwrap().accepted);
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(calls.load(Ordering::SeqCst), before);
    // Revoke must succeed even in `human_only` mode (§10.6).
    let revoked = daemon.human.reflect_consent_revoke().await.unwrap();
    assert!(revoked.active.is_none());

    daemon.stop().await;

    // 5. Pending background proposals >= 20 -> PausedPendingLimit, 0 calls!
    {
        let mut truth = TruthStore::open_or_init_at(&paths, now_base).unwrap();
        truth
            .set_access_policy(Some(AgentAccessMode::Full), None, now_base)
            .unwrap();
        let consent = truth
            .set_reflect_consent(
                &ReflectConsentSetRequest {
                    sources: vec![ReflectConsentSource {
                        provider: SourceProvider::ClaudeCode,
                        engine_id: opus_eid.clone(),
                        engine_kind: ReflectEngineKind::ClaudeCode,
                        destination: "claude".into(),
                        model: "opus".into(),
                    }],
                    project_ids: vec![proj_id.clone()],
                    include_backlog: true,
                    expected_revision: None,
                },
                now_base,
            )
            .unwrap();
        // Seed 4 sessions * 5 proposals = 20 pending background proposals (using earlier day
        // timestamp so daily limit is NOT hit, only pending limit!).
        let old_day_ms = now_base - 48 * 3_600_000;
        for s_idx in 0..4 {
            let sid_nat = format!("nat-pend-{s_idx}");
            let mut msgs = Vec::new();
            let mut quotes = Vec::new();
            for m_idx in 0..5 {
                let text = format!("Preference quote s{s_idx} m{m_idx} unique.");
                quotes.push((format!("dk-p-{s_idx}-{m_idx}"), text));
            }
            for (dk, text) in &quotes {
                msgs.push((dk.as_str(), old_day_ms, text.as_str(), vec![], vec![]));
            }
            let (_, sid) = seed_project_and_session(
                &mut truth,
                "/work/g6",
                "claude_code",
                &sid_nat,
                &msgs,
                old_day_ms,
            );
            let ReflectMaterialOutcome::Ready(mat) = truth
                .load_reflect_material(&ReflectMaterialRequest {
                    session_id: sid.clone(),
                    expected_consent_revision: Some(consent.revision),
                    now_ms: now_base,
                    reflect_run_dir: None,
                })
                .unwrap()
            else {
                panic!("expected ready reflect material");
            };
            let props: Vec<ReflectProposalInput> = mat.chunks[0]
                .turns
                .iter()
                .enumerate()
                .map(|(i, turn)| ReflectProposalInput {
                    event_id: turn.event_id.clone(),
                    category: Category::Preference,
                    stance: Stance::Affirmed,
                    title: format!("Pending {s_idx}-{i}"),
                    body: format!("Body {s_idx}-{i}"),
                    reason: "r".into(),
                    quote: turn.user_text.clone(),
                    supersedes_memory_id: None,
                    expected_target_effective_version: None,
                })
                .collect();
            let WriteReflectProposalsOutcome::Committed(rep) = truth
                .write_reflect_proposals(
                    &WriteReflectProposalsRequest {
                        session_id: sid,
                        expected_consent_revision: consent.revision,
                        engine_id: opus_eid.clone(),
                        seen_messages: vec![],
                        proposals: props,
                        expected_material: None,
                        reflect_run_dir: None,
                    },
                    old_day_ms,
                )
                .unwrap()
            else {
                panic!("expected committed pending seed");
            };
            assert_eq!(rep.written.len(), 5);
        }
        // Seed one more unreflected quiet session.
        seed_project_and_session(
            &mut truth,
            "/work/g6",
            "claude_code",
            "nat-waiting-under-pend",
            &[(
                "dk-wp-1",
                now_base - REFLECT_QUIET_MS - 60_000,
                "Waiting while pending limit is full.",
                vec![],
                vec![],
            )],
            now_base,
        );
    }

    calls.store(0, Ordering::SeqCst);
    let daemon = RunningDaemon::start(
        DaemonConfig::new(paths.clone())
            .with_clock(clock_fn.clone())
            .with_reflect_engine_factory(Arc::clone(&factory)),
    )
    .await;
    let st = daemon
        .human
        .reflect(&HumanReflectRequest::default())
        .await
        .unwrap()
        .status;
    assert_eq!(st.pending_proposals, REFLECT_PENDING_PROPOSAL_LIMIT);
    assert_eq!(st.state, ReflectWorkerState::PausedPendingLimit);
    assert!(!daemon.human.reflect_run().await.unwrap().accepted);
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    daemon.stop().await;

    // 6. Daily limit >= 20 -> PausedDailyLimit, 0 calls (and persists across restart!).
    let (_tmp2, paths2) = short_temp_paths("sbr1d20");
    write_config(
        &paths2,
        r#"version = 1
[reflect]
claude_code = "claude"
[reflect.engines.claude]
kind = "claude-code"
program = "/opt/fake/claude"
model = "opus"
"#,
    );
    {
        let mut truth = TruthStore::open_or_init_at(&paths2, now_base).unwrap();
        let (pid, _) = seed_project_and_session(
            &mut truth,
            "/work/d20",
            "claude_code",
            "nat-d20-extra",
            &[(
                "dk-d20-extra",
                now_base - REFLECT_QUIET_MS - 60_000,
                "Extra session after 20 reflected today.",
                vec![],
                vec![],
            )],
            now_base,
        );
        let consent = truth
            .set_reflect_consent(
                &ReflectConsentSetRequest {
                    sources: vec![ReflectConsentSource {
                        provider: SourceProvider::ClaudeCode,
                        engine_id: opus_eid.clone(),
                        engine_kind: ReflectEngineKind::ClaudeCode,
                        destination: "claude".into(),
                        model: "opus".into(),
                    }],
                    project_ids: vec![pid],
                    include_backlog: true,
                    expected_revision: None,
                },
                now_base,
            )
            .unwrap();
        for i in 0..REFLECT_DAILY_SESSION_LIMIT {
            let (_, sid) = seed_project_and_session(
                &mut truth,
                "/work/d20",
                "claude_code",
                &format!("nat-d20-{i}"),
                &[(
                    &format!("dk-d20-{i}"),
                    now_base - REFLECT_QUIET_MS - 120_000,
                    "Done today.",
                    vec![],
                    vec![],
                )],
                now_base,
            );
            let WriteReflectProposalsOutcome::Committed(_) = truth
                .write_reflect_proposals(
                    &WriteReflectProposalsRequest {
                        session_id: sid,
                        expected_consent_revision: consent.revision,
                        engine_id: opus_eid.clone(),
                        seen_messages: vec![siltbed_core::reflect::ReflectSeenMessage {
                            provider: SourceProvider::ClaudeCode,
                            dedupe_key: format!("dk-d20-{i}"),
                        }],
                        proposals: vec![],
                        expected_material: None,
                        reflect_run_dir: None,
                    },
                    now_base,
                )
                .unwrap()
            else {
                panic!("expected committed");
            };
        }
    }

    calls.store(0, Ordering::SeqCst);
    let daemon = RunningDaemon::start(
        DaemonConfig::new(paths2.clone())
            .with_clock(clock_fn.clone())
            .with_reflect_engine_factory(Arc::clone(&factory)),
    )
    .await;
    let st = daemon
        .human
        .reflect(&HumanReflectRequest::default())
        .await
        .unwrap()
        .status;
    assert_eq!(st.reflected_today, REFLECT_DAILY_SESSION_LIMIT);
    assert!(matches!(
        st.state,
        ReflectWorkerState::PausedDailyLimit { .. }
    ));
    assert!(!daemon.human.reflect_run().await.unwrap().accepted);
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // Advance clock past local midnight (+25 hours) and wake -> daily limit resets & runs!
    clock.fetch_add(25 * 3_600_000, Ordering::SeqCst);
    let _ = daemon.human.reflect_reload().await.unwrap();
    wait_until("reflect after local midnight reset", || async {
        calls.load(Ordering::SeqCst) == 1
    })
    .await;
    daemon.stop().await;
}

#[tokio::test]
async fn r1_in_flight_interleaving_cancels_and_prevents_writes_for_all_mutations() {
    #[derive(Clone, Copy)]
    enum InterleaveCase {
        RevokeConsent,
        PurgeSession,
        PurgeProject,
        PurgeMemory,
        NoEgress,
        HumanOnly,
        Shutdown,
    }

    for case in [
        InterleaveCase::RevokeConsent,
        InterleaveCase::PurgeSession,
        InterleaveCase::PurgeProject,
        InterleaveCase::PurgeMemory,
        InterleaveCase::NoEgress,
        InterleaveCase::HumanOnly,
        InterleaveCase::Shutdown,
    ] {
        let (_tmp, paths) = short_temp_paths("sbr1il");
        let now_ms: i64 = 1_760_000_000_000;
        let clock = Arc::new(move || now_ms);
        write_config(
            &paths,
            r#"version = 1
[reflect]
claude_code = "claude"
[reflect.engines.claude]
kind = "claude-code"
program = "/opt/fake/claude"
model = "sonnet"
"#,
        );

        let (proj_id, sess_id, mem_id) = {
            let mut truth = TruthStore::open_or_init_at(&paths, now_ms).unwrap();
            let (pid, sid) = seed_project_and_session(
                &mut truth,
                "/work/il",
                "claude_code",
                "nat-il-1",
                &[(
                    "dk-il-1",
                    now_ms - REFLECT_QUIET_MS - 60_000,
                    "Always run cargo test before commit.",
                    vec![],
                    vec![],
                )],
                now_ms,
            );
            // Seed a memory linked to this session for the PurgeMemory case.
            let mid = match truth
                .remember(
                    &siltbed_store::RememberRequest {
                        actor: siltbed_core::trust::WriteActor::Human,
                        scope: Scope::Project,
                        project_id: Some(pid.clone()),
                        origin_project_id: Some(pid.clone()),
                        lifecycle: Lifecycle::Durable,
                        topic_key: Some("il/mem".into()),
                        memory_id: None,
                        expected_version: None,
                        supersedes_memory_id: None,
                        supersede_decision: None,
                        category: Category::Workflow,
                        stance: Stance::Affirmed,
                        title: "Existing mem".into(),
                        body: "Existing body.".into(),
                        reason: "seed".into(),
                        quote: None,
                        unverified_quote: None,
                        refs: vec![],
                        provider: Some("claude_code".into()),
                        native_session_id: Some("nat-il-1".into()),
                        git_branch: None,
                        confidence: 1.0,
                        valid_from: None,
                        valid_to: None,
                        expires_at: None,
                        idempotency_key: None,
                        allow_global_policy_override: false,
                    },
                    now_ms,
                )
                .unwrap()
            {
                siltbed_store::RememberOutcome::Written { state, .. } => state.memory_id,
                other => panic!("unexpected remember: {other:?}"),
            };
            let eid = compute_reflect_engine_id(
                ReflectEngineKind::ClaudeCode,
                "/opt/fake/claude",
                "sonnet",
            );
            truth
                .set_reflect_consent(
                    &ReflectConsentSetRequest {
                        sources: vec![ReflectConsentSource {
                            provider: SourceProvider::ClaudeCode,
                            engine_id: eid,
                            engine_kind: ReflectEngineKind::ClaudeCode,
                            destination: "claude".into(),
                            model: "sonnet".into(),
                        }],
                        project_ids: vec![pid.clone()],
                        include_backlog: true,
                        expected_revision: None,
                    },
                    now_ms,
                )
                .unwrap();
            (pid, sid, mid)
        };

        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));
        let release_flag = Arc::new(AtomicBool::new(false));
        let observed_cancel = Arc::new(AtomicBool::new(false));
        let calls = Arc::new(AtomicUsize::new(0));

        let factory = {
            let entered_tx = Arc::clone(&entered_tx);
            let release_flag = Arc::clone(&release_flag);
            let observed_cancel = Arc::clone(&observed_cancel);
            mock_factory(
                Arc::clone(&calls),
                Arc::new(move |_eng, _prompt, cancel| {
                    if let Some(tx) = entered_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    let wait_limit = Instant::now() + Duration::from_secs(5);
                    while !release_flag.load(Ordering::SeqCst) {
                        if cancel.load(Ordering::SeqCst) {
                            observed_cancel.store(true, Ordering::SeqCst);
                            return Err(ReflectError::Cancelled);
                        }
                        if Instant::now() >= wait_limit {
                            break;
                        }
                        thread::sleep(Duration::from_millis(10));
                    }
                    // Return a valid proposal to prove the atomic recheck blocks it even if
                    // engine returned without noticing cancel (e.g. direct DB no_egress update).
                    Ok(json!({
                        "items": [{
                            "action": "new",
                            "category": "workflow",
                            "title": "Run cargo test",
                            "body": "Always run cargo test before commit.",
                            "reason": "commit rule",
                            "from": "U1",
                            "quote": "Always run cargo test before commit."
                        }]
                    })
                    .to_string())
                }),
            )
        };

        let daemon = RunningDaemon::start(
            DaemonConfig::new(paths.clone())
                .with_clock(clock)
                .with_reflect_engine_factory(factory),
        )
        .await;

        tokio::task::spawn_blocking(move || {
            entered_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("reflect engine did not enter in time");
        })
        .await
        .unwrap();

        match case {
            InterleaveCase::RevokeConsent => {
                daemon.human.reflect_consent_revoke().await.unwrap();
                wait_until("cancel observed on revoke", || async {
                    observed_cancel.load(Ordering::SeqCst)
                })
                .await;
            }
            InterleaveCase::PurgeSession => {
                let plan = daemon
                    .human
                    .purge_plan(&HumanPurgePlanRequest {
                        target: PurgeTarget::Session(sess_id.clone()),
                    })
                    .await
                    .unwrap();
                let PurgePlanOutcome::Planned(p) = plan.outcome else {
                    panic!("expected planned purge");
                };
                daemon
                    .human
                    .purge(&HumanPurgeRequest {
                        target: PurgeTarget::Session(sess_id.clone()),
                        plan_token: p.plan_token,
                    })
                    .await
                    .unwrap();
                wait_until("cancel observed on purge session", || async {
                    observed_cancel.load(Ordering::SeqCst)
                })
                .await;
            }
            InterleaveCase::PurgeProject => {
                let plan = daemon
                    .human
                    .purge_plan(&HumanPurgePlanRequest {
                        target: PurgeTarget::Project(proj_id.clone()),
                    })
                    .await
                    .unwrap();
                let PurgePlanOutcome::Planned(p) = plan.outcome else {
                    panic!("expected planned purge");
                };
                daemon
                    .human
                    .purge(&HumanPurgeRequest {
                        target: PurgeTarget::Project(proj_id.clone()),
                        plan_token: p.plan_token,
                    })
                    .await
                    .unwrap();
                wait_until("cancel observed on purge project", || async {
                    observed_cancel.load(Ordering::SeqCst)
                })
                .await;
            }
            InterleaveCase::PurgeMemory => {
                let plan = daemon
                    .human
                    .purge_plan(&HumanPurgePlanRequest {
                        target: PurgeTarget::Memory(mem_id.clone()),
                    })
                    .await
                    .unwrap();
                let PurgePlanOutcome::Planned(p) = plan.outcome else {
                    panic!("expected planned purge");
                };
                daemon
                    .human
                    .purge(&HumanPurgeRequest {
                        target: PurgeTarget::Memory(mem_id.clone()),
                        plan_token: p.plan_token,
                    })
                    .await
                    .unwrap();
                wait_until("cancel observed on purge memory", || async {
                    observed_cancel.load(Ordering::SeqCst)
                })
                .await;
            }
            InterleaveCase::NoEgress => {
                // Toggle `no_egress = 1` in SQLite while engine is mid-flight, then release engine.
                sqlite3_exec(
                    &paths.store_db(),
                    &format!(
                        "UPDATE projects SET no_egress = 1 WHERE id = '{}';",
                        proj_id.as_str()
                    ),
                );
                release_flag.store(true, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(120)).await;
            }
            InterleaveCase::HumanOnly => {
                daemon
                    .human
                    .access_set(&HumanAccessSetRequest {
                        agent_mode: Some(AgentAccessMode::HumanOnly),
                        require_terminal: None,
                    })
                    .await
                    .unwrap();
                wait_until("cancel observed on human_only", || async {
                    observed_cancel.load(Ordering::SeqCst)
                })
                .await;
            }
            InterleaveCase::Shutdown => {
                let started = Instant::now();
                daemon.stop().await;
                assert!(started.elapsed() < Duration::from_secs(4));
                assert!(observed_cancel.load(Ordering::SeqCst));
                let cnt =
                    sqlite3_scalar_i64(&paths.store_db(), "SELECT COUNT(*) FROM reflect_outputs;");
                assert_eq!(cnt, 0);
                continue;
            }
        }

        release_flag.store(true, Ordering::SeqCst);
        let reviews = daemon
            .human
            .review(&HumanReviewRequest::default())
            .await
            .unwrap();
        assert_eq!(
            reviews.total, 0,
            "zero background proposals may be written after interleaving"
        );
        daemon.stop().await;
    }
}

#[tokio::test]
async fn r1_pause_isolation_backoff_expiry_retry_after_and_bad_output_rules() {
    let (_tmp, paths) = short_temp_paths("sbr1bk");
    let now_base: i64 = 1_760_000_000_000;
    let clock = Arc::new(AtomicI64::new(now_base));
    let clock_fn: Arc<dyn Fn() -> i64 + Send + Sync> = {
        let c = Arc::clone(&clock);
        Arc::new(move || c.load(Ordering::SeqCst))
    };

    write_config(
        &paths,
        &claude_and_codex_config("/opt/fake/claude", "/opt/fake/codex"),
    );

    let (proj_id, claude_sid, codex_sid) = {
        let mut truth = TruthStore::open_or_init_at(&paths, now_base).unwrap();
        let (pid, c_sid) = seed_project_and_session(
            &mut truth,
            "/work/bk",
            "claude_code",
            "nat-bk-claude",
            &[(
                "dk-bk-c1",
                now_base - REFLECT_QUIET_MS - 60_000,
                "Prefer strict clippy checks in Claude sessions.",
                vec![],
                vec![],
            )],
            now_base,
        );
        let (_, x_sid) = seed_project_and_session(
            &mut truth,
            "/work/bk",
            "codex",
            "nat-bk-codex",
            &[(
                "dk-bk-x1",
                now_base - REFLECT_QUIET_MS - 60_000,
                "Prefer small atomic commits in Codex sessions.",
                vec![],
                vec![],
            )],
            now_base,
        );
        let c_eid =
            compute_reflect_engine_id(ReflectEngineKind::ClaudeCode, "/opt/fake/claude", "sonnet");
        let x_eid =
            compute_reflect_engine_id(ReflectEngineKind::Codex, "/opt/fake/codex", "default");
        truth
            .set_reflect_consent(
                &ReflectConsentSetRequest {
                    sources: vec![
                        ReflectConsentSource {
                            provider: SourceProvider::ClaudeCode,
                            engine_id: c_eid,
                            engine_kind: ReflectEngineKind::ClaudeCode,
                            destination: "claude".into(),
                            model: "sonnet".into(),
                        },
                        ReflectConsentSource {
                            provider: SourceProvider::Codex,
                            engine_id: x_eid,
                            engine_kind: ReflectEngineKind::Codex,
                            destination: "codex".into(),
                            model: "default".into(),
                        },
                    ],
                    project_ids: vec![pid.clone()],
                    include_backlog: true,
                    expected_revision: None,
                },
                now_base,
            )
            .unwrap();
        (pid, c_sid, x_sid)
    };
    let _ = (proj_id, claude_sid, codex_sid);

    let claude_fail = Arc::new(AtomicBool::new(true));
    let claude_calls = Arc::new(AtomicUsize::new(0));
    let codex_calls = Arc::new(AtomicUsize::new(0));
    let total_calls = Arc::new(AtomicUsize::new(0));

    let factory = {
        let claude_fail = Arc::clone(&claude_fail);
        let claude_calls = Arc::clone(&claude_calls);
        let codex_calls = Arc::clone(&codex_calls);
        mock_factory(
            Arc::clone(&total_calls),
            Arc::new(move |eng, _prompt, _cancel| {
                if eng == "claude" {
                    claude_calls.fetch_add(1, Ordering::SeqCst);
                    if claude_fail.load(Ordering::SeqCst) {
                        // Retry-After 15 minutes (> 10m base) -> pause should honor 15m!
                        return Err(ReflectError::HttpRateLimited {
                            retry_after: Some(Duration::from_mins(15)),
                        });
                    }
                    Ok(json!({
                        "items": [{
                            "action": "new",
                            "category": "workflow",
                            "title": "Strict clippy",
                            "body": "Prefer strict clippy checks in Claude sessions.",
                            "reason": "quality",
                            "from": "U1",
                            "quote": "Prefer strict clippy checks in Claude sessions."
                        }]
                    })
                    .to_string())
                } else {
                    codex_calls.fetch_add(1, Ordering::SeqCst);
                    Ok(json!({
                        "items": [{
                            "action": "new",
                            "category": "workflow",
                            "title": "Atomic commits",
                            "body": "Prefer small atomic commits in Codex sessions.",
                            "reason": "git hygiene",
                            "from": "U1",
                            "quote": "Prefer small atomic commits in Codex sessions."
                        }]
                    })
                    .to_string())
                }
            }),
        )
    };

    let daemon = RunningDaemon::start(
        DaemonConfig::new(paths.clone())
            .with_clock(clock_fn.clone())
            .with_reflect_engine_factory(factory),
    )
    .await;

    // Claude hits rate limit and pauses; Codex MUST STILL succeed unaffected!
    wait_until("codex finishes while claude pauses", || async {
        let st = daemon
            .human
            .reflect(&HumanReflectRequest::default())
            .await
            .unwrap()
            .status;
        st.reflected_today == 1
            && st.sources.iter().any(|s| {
                s.provider == SourceProvider::ClaudeCode
                    && s.pause_reason.as_deref() == Some("http_rate_limited")
            })
    })
    .await;

    assert_eq!(claude_calls.load(Ordering::SeqCst), 1);
    assert_eq!(codex_calls.load(Ordering::SeqCst), 1);

    // Rate-limited error must NOT count as a session failure.
    let st = daemon
        .human
        .reflect(&HumanReflectRequest::default())
        .await
        .unwrap()
        .status;
    assert_eq!(st.failed_sessions, 0);
    let claude_src = st
        .sources
        .iter()
        .find(|s| s.provider == SourceProvider::ClaudeCode)
        .unwrap();
    // Retry-After was 15 min (> 10 min base), so retry_at_ms == now_base + 15 min!
    assert_eq!(claude_src.retry_at_ms, Some(now_base + 15 * 60_000));

    // Advance clock only 10 minutes (< 15 min): still paused, 0 new calls!
    clock.fetch_add(10 * 60_000, Ordering::SeqCst);
    let _ = daemon.human.reflect_reload().await.unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(claude_calls.load(Ordering::SeqCst), 1);

    // Advance clock another 5 minutes (= 15 min total) and allow claude to succeed -> retries!
    claude_fail.store(false, Ordering::SeqCst);
    clock.fetch_add(5 * 60_000, Ordering::SeqCst);
    let _ = daemon.human.reflect_reload().await.unwrap();
    wait_until(
        "claude retries after pause expires and succeeds",
        || async {
            let st = daemon
                .human
                .reflect(&HumanReflectRequest::default())
                .await
                .unwrap()
                .status;
            st.reflected_today == 2 && st.pending_proposals == 2
        },
    )
    .await;
    assert_eq!(claude_calls.load(Ordering::SeqCst), 2);
    daemon.stop().await;
}

#[tokio::test]
async fn r1_real_script_and_loopback_http_e2e_verify_bytes_redaction_and_concurrency() {
    let (tmp, paths) = short_temp_paths("sbr1e2e");
    let now_ms: i64 = 1_760_000_000_000;
    let clock = Arc::new(move || now_ms);

    // Leave a stale crash directory under `<root>/run/reflect/r-*` before daemon start.
    let stale_dir = paths.reflect_run_dir().join("r-0123456789abcdef");
    fs::create_dir_all(stale_dir.join("cwd")).unwrap();

    // 1. Fake executable script capturing stdin, argv, and env for `claude-code`.
    let capture_dir = tmp.path().join("cap");
    fs::create_dir_all(&capture_dir).unwrap();
    let stdin_cap = capture_dir.join("stdin.txt");
    let argv_cap = capture_dir.join("argv.txt");
    let env_cap = capture_dir.join("env.txt");
    let script = write_fake_script(
        tmp.path(),
        "fake-claude-e2e",
        &format!(
            r#"
cat > "{stdin}"
printf '%s\n' "$@" > "{argv}"
env > "{env}"
printf '%s\n' '{{"structured_output":{{"items":[{{"action":"new","category":"preference","title":"Use cargo test","body":"Always run cargo test before opening a PR.","reason":"pre-PR check","from":"U1","quote":"Always run cargo test before opening a PR."}}]}}}}'
"#,
            stdin = stdin_cap.display(),
            argv = argv_cap.display(),
            env = env_cap.display(),
        ),
    );

    // 2. Loopback HTTP server capturing every request byte for `codex` -> `my-api`.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let http_captured = Arc::new(Mutex::new(Vec::<(String, Option<usize>, usize)>::new()));
    let http_cap_bg = Arc::clone(&http_captured);
    let http_stop = Arc::new(AtomicBool::new(false));
    let http_stop_bg = Arc::clone(&http_stop);
    listener.set_nonblocking(true).unwrap();

    let http_thread = thread::spawn(move || {
        let content_json = json!({
            "items": [{
                "action": "new",
                "category": "decision",
                "title": "Keep WAL mode",
                "body": "Keep SQLite WAL mode enabled on every store.",
                "reason": "durability",
                "from": "U1",
                "quote": "Keep SQLite WAL mode enabled on every store."
            }]
        })
        .to_string();
        let resp_body = json!({
            "choices": [{ "message": { "content": content_json } }]
        })
        .to_string();
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
            resp_body.len()
        );
        let limit = Instant::now() + Duration::from_secs(15);
        while !http_stop_bg.load(Ordering::SeqCst) && Instant::now() < limit {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let captured = read_full_http_request(&mut stream);
                    http_cap_bg.lock().unwrap().push(captured);
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    write_config(
        &paths,
        &format!(
            r#"version = 1
[reflect]
claude_code = "claude"
codex = "local-api"

[reflect.engines.claude]
kind = "claude-code"
program = "{}"

[reflect.engines.local-api]
kind = "openai-compatible"
base_url = "http://{addr}/v1"
model = "local-demo"
json_schema = true
"#,
            script.display()
        ),
    );

    let fake_secret = ["ghp_", "1234567890abcdef1234567890abcdef123456"].concat();
    let allowed_proj_id = {
        let mut truth = TruthStore::open_or_init_at(&paths, now_ms).unwrap();

        // Unapproved project (must NEVER appear in any byte sent to script or HTTP).
        let _ = seed_project_and_session(
            &mut truth,
            "/work/unapproved-proj",
            "claude_code",
            "nat-unapproved",
            &[(
                "dk-unapp",
                now_ms - REFLECT_QUIET_MS - 60_000,
                "UNAPPROVED_PROJECT_SECRET_CONTENT_XYZ",
                vec![],
                vec![],
            )],
            now_ms,
        );

        // Allowed project, Claude Code session: clean own words + pasted span + T3 span + secret msg.
        let text_with_spans = "Always run cargo test before opening a PR. PASTED_STUFF_NEVER_SEND T3_ADDED_NEVER_SEND";
        let paste_start = "Always run cargo test before opening a PR. "
            .chars()
            .count();
        let paste_end = paste_start + "PASTED_STUFF_NEVER_SEND".chars().count();
        let t3_start = paste_end + 1;
        let t3_end = text_with_spans.chars().count();
        let (pid, _) = seed_project_and_session(
            &mut truth,
            "/work/allowed-proj",
            "claude_code",
            "nat-e2e-claude",
            &[
                (
                    "dk-e2e-c1",
                    now_ms - REFLECT_QUIET_MS - 120_000,
                    text_with_spans,
                    vec![QuotedSpan::new(paste_start, paste_end)],
                    vec![QuotedSpan::new(t3_start, t3_end)],
                ),
                (
                    "dk-e2e-c2-secret",
                    now_ms - REFLECT_QUIET_MS - 60_000,
                    &format!("MY_API_TOKEN_WITHHELD {fake_secret}"),
                    vec![],
                    vec![],
                ),
            ],
            now_ms,
        );

        // Allowed project, Codex session -> routed to loopback HTTP `local-api`.
        let _ = seed_project_and_session(
            &mut truth,
            "/work/allowed-proj",
            "codex",
            "nat-e2e-codex",
            &[
                (
                    "dk-e2e-x1",
                    now_ms - REFLECT_QUIET_MS - 120_000,
                    "Keep SQLite WAL mode enabled on every store.",
                    vec![],
                    vec![],
                ),
                (
                    "dk-e2e-x2-secret",
                    now_ms - REFLECT_QUIET_MS - 60_000,
                    &format!("HTTP_SECRET_LINE_WITHHELD {fake_secret}"),
                    vec![],
                    vec![],
                ),
            ],
            now_ms,
        );

        pid
    };

    // Simulate unredacted secret-bearing messages in `events.text` (e.g. captured before a newer
    // redactor rule) to verify the pre-send re-redaction gate drops the entire message (§3, §10.3).
    sqlite3_exec(
        &paths.store_db(),
        &format!(
            "UPDATE events SET text = 'MY_API_TOKEN_WITHHELD {fake_secret}' WHERE dedupe_key = 'dk-e2e-c2-secret';
             UPDATE events SET text = 'HTTP_SECRET_LINE_WITHHELD {fake_secret}' WHERE dedupe_key = 'dk-e2e-x2-secret';"
        ),
    );

    // Start daemon with default `ConfiguredReflectEngine` factory!
    let daemon = RunningDaemon::start(DaemonConfig::new(paths.clone()).with_clock(clock)).await;

    // Startup MUST have cleaned up the stale `r-0123456789abcdef` directory!
    assert!(
        !stale_dir.exists(),
        "daemon startup must clean stale r-* work dirs"
    );

    // Query preview via `/v1/human/reflect` first and verify unknown fields are rejected.
    let preview_resp = daemon
        .human
        .reflect(&HumanReflectRequest {
            preview: Some(HumanReflectPreviewRequest {
                sources: None,
                project_ids: Some(vec![allowed_proj_id.clone()]),
                cwd: None,
                git_remote: None,
                git_common_dir: None,
                include_backlog: true,
            }),
        })
        .await
        .unwrap();
    let preview = preview_resp.preview.expect("expected preview");
    assert_eq!(preview.sessions, 2);
    assert!(preview.chars > 0);
    // `local-api` is loopback HTTP, `claude` matches `claude_code` -> 0 additional parties!
    assert!(
        preview.additional_party_sources.is_empty(),
        "expected no additional party sources: {:?}",
        preview.additional_party_sources
    );

    // Reject mismatched `engine_id` with fixed `reflect_engine_mismatch`.
    let err = daemon
        .human
        .reflect_consent_set(&HumanReflectConsentSetRequest {
            sources: vec![HumanReflectConsentSetSource {
                provider: SourceProvider::ClaudeCode,
                engine_id: "0".repeat(64),
            }],
            project_ids: vec![allowed_proj_id.clone()],
            include_backlog: true,
            expected_revision: 0,
        })
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        ApiError::Remote { ref code, .. } if code == routes::error_codes::REFLECT_ENGINE_MISMATCH
    ));

    // Grant real consent using preview's exact `engine_id`s.
    daemon
        .human
        .reflect_consent_set(&HumanReflectConsentSetRequest {
            sources: preview
                .sources
                .iter()
                .map(|s| HumanReflectConsentSetSource {
                    provider: s.provider,
                    engine_id: s.engine_id.clone(),
                })
                .collect(),
            project_ids: vec![allowed_proj_id.clone()],
            include_backlog: true,
            expected_revision: 0,
        })
        .await
        .unwrap();

    // Wait for BOTH sessions (fake script + loopback HTTP) to finish!
    wait_until("both script and HTTP reflections committed", || async {
        let st = daemon
            .human
            .reflect(&HumanReflectRequest::default())
            .await
            .unwrap()
            .status;
        st.reflected_today == 2 && st.pending_proposals == 2
    })
    .await;

    // Inspect EVERY captured byte from fake script:
    let stdin_bytes = fs::read_to_string(&stdin_cap).unwrap();
    let argv_bytes = fs::read_to_string(&argv_cap).unwrap();
    let env_bytes = fs::read_to_string(&env_cap).unwrap();
    assert!(stdin_bytes.contains("Always run cargo test before opening a PR."));
    for forbidden in [
        "UNAPPROVED_PROJECT_SECRET_CONTENT_XYZ",
        "PASTED_STUFF_NEVER_SEND",
        "T3_ADDED_NEVER_SEND",
        "MY_API_TOKEN_WITHHELD",
        fake_secret.as_str(),
    ] {
        assert!(
            !stdin_bytes.contains(forbidden),
            "script stdin leaked forbidden text: {forbidden}"
        );
    }
    assert!(!argv_bytes.contains("Always run cargo test"));
    assert!(!env_bytes.contains("Always run cargo test"));
    assert!(!argv_bytes.contains("--model"));

    // Inspect EVERY captured byte from loopback HTTP server (verifying full Content-Length read):
    let http_reqs = http_captured.lock().unwrap().clone();
    assert_eq!(http_reqs.len(), 1);
    let (http_raw, declared_len, actual_body_len) = &http_reqs[0];
    let declared_len = declared_len.expect("HTTP request must declare Content-Length");
    assert!(declared_len > 0, "HTTP request body must be non-empty");
    assert_eq!(
        *actual_body_len, declared_len,
        "HTTP request body must match declared Content-Length before checking leaks"
    );
    assert!(http_raw.contains("Keep SQLite WAL mode enabled on every store."));
    for forbidden in [
        "UNAPPROVED_PROJECT_SECRET_CONTENT_XYZ",
        "HTTP_SECRET_LINE_WITHHELD",
        fake_secret.as_str(),
    ] {
        assert!(
            !http_raw.contains(forbidden),
            "HTTP request leaked forbidden text: {forbidden}"
        );
    }

    // Verify Agent API cannot access `/v1/agent/reflect*` (404) and cannot see unapproved proposals.
    let recall = daemon
        .agent
        .recall(&AgentRecallRequest {
            context: AgentContext {
                provider: "claude_code".into(),
                native_session_id: Some("nat-e2e-claude".into()),
                t3_thread_id: None,
                cwd: Some("/work/allowed-proj".into()),
                git_remote: None,
                git_common_dir: None,
                git_branch: None,
            },
            queries: vec!["cargo test".into()],
            layer: RecallLayer::Refined,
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
    if let siltbed_core::api::search::RecallOutcome::Ok(res) = recall {
        assert!(
            res.hits.is_empty(),
            "agent recall must not see unapproved background proposals"
        );
    }

    http_stop.store(true, Ordering::SeqCst);
    daemon.stop().await;
    let _ = http_thread.join();
}

#[tokio::test]
async fn r1_collection_search_and_write_proceed_while_reflect_waits_on_slow_model() {
    let (_tmp, paths) = short_temp_paths("sbr1conc");
    let now_ms: i64 = 1_760_000_000_000;
    let clock = Arc::new(move || now_ms);

    write_config(
        &paths,
        r#"version = 1
[reflect]
claude_code = "claude"
[reflect.engines.claude]
kind = "claude-code"
program = "/opt/fake/claude"
"#,
    );

    {
        let mut truth = TruthStore::open_or_init_at(&paths, now_ms).unwrap();
        let (pid, _) = seed_project_and_session(
            &mut truth,
            "/work/conc",
            "claude_code",
            "nat-conc-1",
            &[(
                "dk-conc-1",
                now_ms - REFLECT_QUIET_MS - 60_000,
                "Slow reflection session text.",
                vec![],
                vec![],
            )],
            now_ms,
        );
        let eid =
            compute_reflect_engine_id(ReflectEngineKind::ClaudeCode, "/opt/fake/claude", "default");
        truth
            .set_reflect_consent(
                &ReflectConsentSetRequest {
                    sources: vec![ReflectConsentSource {
                        provider: SourceProvider::ClaudeCode,
                        engine_id: eid,
                        engine_kind: ReflectEngineKind::ClaudeCode,
                        destination: "claude".into(),
                        model: "default".into(),
                    }],
                    project_ids: vec![pid],
                    include_backlog: true,
                    expected_revision: None,
                },
                now_ms,
            )
            .unwrap();
    }

    let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
    let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));
    let release = Arc::new(AtomicBool::new(false));
    let calls = Arc::new(AtomicUsize::new(0));
    let factory = {
        let entered_tx = Arc::clone(&entered_tx);
        let release = Arc::clone(&release);
        mock_factory(
            Arc::clone(&calls),
            Arc::new(move |_, _, cancel| {
                if let Some(tx) = entered_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                let limit = Instant::now() + Duration::from_secs(10);
                while !release.load(Ordering::SeqCst)
                    && !cancel.load(Ordering::SeqCst)
                    && Instant::now() < limit
                {
                    thread::sleep(Duration::from_millis(10));
                }
                Ok(r#"{"items":[]}"#.to_owned())
            }),
        )
    };

    let daemon = RunningDaemon::start(
        DaemonConfig::new(paths.clone())
            .with_clock(clock)
            .with_reflect_engine_factory(factory),
    )
    .await;

    // Wait until reflection is actively blocked inside the model call.
    tokio::task::spawn_blocking(move || {
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("reflect did not enter model call");
    })
    .await
    .unwrap();

    // While reflection is blocked: scan (collect), remember (write), and recall (search) MUST ALL succeed promptly!
    let scan_rep = tokio::time::timeout(Duration::from_secs(3), daemon.human.scan())
        .await
        .expect("scan blocked by reflect!")
        .unwrap();
    assert!(
        scan_rep.source_errors.is_empty(),
        "unexpected source errors: {:?}",
        scan_rep.source_errors
    );

    let rem = tokio::time::timeout(
        Duration::from_secs(3),
        daemon.agent.remember(&AgentRememberRequest {
            context: AgentContext {
                provider: "claude_code".into(),
                native_session_id: Some("nat-conc-1".into()),
                t3_thread_id: None,
                cwd: Some("/work/conc".into()),
                git_remote: None,
                git_common_dir: None,
                git_branch: None,
            },
            scope: Scope::Project,
            project: BootstrapProjectSelector::Current,
            lifecycle: Lifecycle::Durable,
            topic_key: Some("conc/check".into()),
            memory_id: None,
            expected_version: None,
            supersedes_memory_id: None,
            category: Category::Fact,
            stance: Stance::Affirmed,
            title: "Concurrent write".into(),
            body: "Write succeeded while reflect was waiting.".into(),
            reason: "test".into(),
            quote: None,
            refs: vec![],
            confidence: 1.0,
            valid_from: None,
            valid_to: None,
            expires_at: None,
            idempotency_key: None,
        }),
    )
    .await
    .expect("remember blocked by reflect!")
    .unwrap();
    assert!(matches!(rem, RememberOutcome::Written { .. }));

    // Ensure the background FTS index has finished opening before calling `recall` so busy-host
    // startup jitter never produces a transient 503 `index_not_ready`.
    wait_until("FTS index ready before recall", || async {
        daemon.human.status().await.is_ok_and(|st| st.index_ready)
    })
    .await;

    let rec = tokio::time::timeout(
        Duration::from_secs(3),
        daemon.agent.recall(&AgentRecallRequest {
            context: AgentContext {
                provider: "claude_code".into(),
                native_session_id: Some("nat-conc-1".into()),
                t3_thread_id: None,
                cwd: Some("/work/conc".into()),
                git_remote: None,
                git_common_dir: None,
                git_branch: None,
            },
            queries: vec!["Concurrent".into()],
            layer: RecallLayer::All,
            project: ReadProjectSelector::Current,
            after: None,
            before: None,
            as_of: None,
            include_current_session: true,
            limit: 10,
            cursor: None,
            caller: None,
        }),
    )
    .await
    .expect("recall blocked by reflect!")
    .unwrap();
    assert!(matches!(
        rec,
        siltbed_core::api::search::RecallOutcome::Ok(_)
    ));

    release.store(true, Ordering::SeqCst);
    daemon.stop().await;
}

#[tokio::test]
async fn r1_collector_leak_pauses_leaking_engine_and_shutdown_abandons_hung_http() {
    let (tmp, paths) = short_temp_paths("sbr1lk");
    let now_ms: i64 = 1_760_000_000_000;
    let clock = Arc::new(move || now_ms);

    // Prepare a hung loopback HTTP server for `codex` -> `hung-api` to verify bounded shutdown.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (http_connected_tx, http_connected_rx) = std::sync::mpsc::channel::<()>();
    let (http_release_tx, http_release_rx) = std::sync::mpsc::channel::<()>();
    let http_srv = thread::spawn(move || {
        if let Ok((_stream, _)) = listener.accept() {
            let _ = http_connected_tx.send(());
            let _ = http_release_rx.recv_timeout(Duration::from_secs(10));
        }
    });

    write_config(
        &paths,
        &format!(
            r#"version = 1
[reflect]
claude_code = "claude"
codex = "hung-api"

[reflect.engines.claude]
kind = "claude-code"
program = "/opt/fake/claude"

[reflect.engines.hung-api]
kind = "openai-compatible"
base_url = "http://{addr}/v1"
model = "hung-model"
"#
        ),
    );

    // Seed a leaked Claude Code transcript under `<root>/run/reflect/`.
    let claude_home = tmp.path().join("claude-home");
    let claude_proj = claude_home.join("projects/leaked");
    fs::create_dir_all(&claude_proj).unwrap();
    let leak_uuid = "99999999-9999-4999-8999-999999999999";
    fs::write(
        claude_proj.join(format!("{leak_uuid}.jsonl")),
        format!(
            "{}\n",
            json!({
                "type": "user",
                "uuid": "lk-u1",
                "timestamp": "2026-12-31T01:00:00Z",
                "cwd": format!("{}/r-0123456789abcdef/cwd", paths.reflect_run_dir().display()),
                "message": {"role": "user", "content": "LEAKED_REFLECT_TURN"}
            })
        ),
    )
    .unwrap();

    // Seed a quiet Codex session so `hung-api` connects and blocks on HTTP read.
    {
        let mut truth = TruthStore::open_or_init_at(&paths, now_ms).unwrap();
        let (pid, _) = seed_project_and_session(
            &mut truth,
            "/work/lk",
            "codex",
            "nat-lk-codex",
            &[(
                "dk-lk-x1",
                now_ms - REFLECT_QUIET_MS - 60_000,
                "Trigger hung HTTP server for shutdown test.",
                vec![],
                vec![],
            )],
            now_ms,
        );
        let c_eid =
            compute_reflect_engine_id(ReflectEngineKind::ClaudeCode, "/opt/fake/claude", "default");
        let x_eid = compute_reflect_engine_id(
            ReflectEngineKind::OpenAiCompatible,
            &format!("http://{addr}/v1"),
            "hung-model",
        );
        truth
            .set_reflect_consent(
                &ReflectConsentSetRequest {
                    sources: vec![
                        ReflectConsentSource {
                            provider: SourceProvider::ClaudeCode,
                            engine_id: c_eid,
                            engine_kind: ReflectEngineKind::ClaudeCode,
                            destination: "claude".into(),
                            model: "default".into(),
                        },
                        ReflectConsentSource {
                            provider: SourceProvider::Codex,
                            engine_id: x_eid,
                            engine_kind: ReflectEngineKind::OpenAiCompatible,
                            destination: "127.0.0.1".into(),
                            model: "hung-model".into(),
                        },
                    ],
                    project_ids: vec![pid],
                    include_backlog: true,
                    expected_revision: None,
                },
                now_ms,
            )
            .unwrap();
    }

    let daemon = RunningDaemon::start(
        DaemonConfig::new(paths.clone())
            .with_clock(clock)
            .with_homes(VendorHomes {
                claude: Some(claude_home),
                codex: None,
                gemini: None,
                t3: None,
            }),
    )
    .await;

    // Trigger collector scan -> detects leaked transcript and pauses ONLY `claude` with `session_left_behind`!
    let _ = daemon.human.scan().await.unwrap();
    wait_until("claude paused with session_left_behind", || async {
        let st = daemon
            .human
            .reflect(&HumanReflectRequest::default())
            .await
            .unwrap()
            .status;
        st.sources.iter().any(|s| {
            s.provider == SourceProvider::ClaudeCode
                && s.pause_reason.as_deref() == Some("session_left_behind")
        })
    })
    .await;

    // Confirm `hung-api` connected (Codex was NOT paused by Claude's leak!).
    tokio::task::spawn_blocking(move || {
        http_connected_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("hung-api did not receive connection");
    })
    .await
    .unwrap();

    // Shutdown MUST finish promptly (abandoning blocked HTTP read, NOT waiting 180 seconds!).
    let stop_started = Instant::now();
    daemon.stop().await;
    assert!(
        stop_started.elapsed() < Duration::from_secs(4),
        "daemon shutdown took {:?} with hung HTTP server",
        stop_started.elapsed()
    );
    let _ = http_release_tx.send(());
    let _ = http_srv.join();
}

#[tokio::test]
async fn r1_multi_chunk_session_caps_at_five_and_three_bad_sessions_pause_engine() {
    let (_tmp, paths) = short_temp_paths("sbr1mc");
    let now_ms: i64 = 1_760_000_000_000;
    let clock = Arc::new(move || now_ms);
    write_config(
        &paths,
        r#"version = 1
[reflect]
claude_code = "claude"
[reflect.engines.claude]
kind = "claude-code"
program = "/opt/fake/claude"
"#,
    );

    // Build a multi-chunk session (> 40_000 chars across 14 user messages of 3500 chars each -> 2 chunks).
    let long_pad = "x".repeat(3_400);
    let mut big_msgs_owned = Vec::new();
    for i in 0..14 {
        big_msgs_owned.push((
            format!("dk-mc-{i}"),
            now_ms - REFLECT_QUIET_MS - 60_000 + i64::from(i),
            format!("Chunk rule {i} alpha. Chunk rule {i} beta. {long_pad}"),
        ));
    }
    let big_msgs: Vec<SeedUserMessage<'_>> = big_msgs_owned
        .iter()
        .map(|(dk, ts, text)| (dk.as_str(), *ts, text.as_str(), vec![], vec![]))
        .collect();

    let proj_id = {
        let mut truth = TruthStore::open_or_init_at(&paths, now_ms).unwrap();
        let (pid, _) = seed_project_and_session(
            &mut truth,
            "/work/mc",
            "claude_code",
            "nat-mc-big",
            &big_msgs,
            now_ms,
        );
        let eid =
            compute_reflect_engine_id(ReflectEngineKind::ClaudeCode, "/opt/fake/claude", "default");
        truth
            .set_reflect_consent(
                &ReflectConsentSetRequest {
                    sources: vec![ReflectConsentSource {
                        provider: SourceProvider::ClaudeCode,
                        engine_id: eid,
                        engine_kind: ReflectEngineKind::ClaudeCode,
                        destination: "claude".into(),
                        model: "default".into(),
                    }],
                    project_ids: vec![pid.clone()],
                    include_backlog: true,
                    expected_revision: None,
                },
                now_ms,
            )
            .unwrap();
        pid
    };

    let calls = Arc::new(AtomicUsize::new(0));
    let chunk_idx = Arc::new(AtomicUsize::new(0));
    let factory = {
        let chunk_idx = Arc::clone(&chunk_idx);
        mock_factory(
            Arc::clone(&calls),
            Arc::new(move |_, prompt, _| {
                let n = chunk_idx.fetch_add(1, Ordering::SeqCst);
                // Extract the first U-turn id present in this chunk's prompt.
                let turn_id = if prompt.contains("id=\"U1\"") {
                    "U1"
                } else {
                    "U12"
                };
                let rule_num = if turn_id == "U1" { 0 } else { 11 };
                // Each chunk proposes 4 items (total 8 across 2 chunks) -> store MUST cap at 5!
                let mut items = Vec::new();
                for j in 0..4 {
                    let q = if j % 2 == 0 {
                        format!("Chunk rule {} alpha.", rule_num + j / 2)
                    } else {
                        format!("Chunk rule {} beta.", rule_num + j / 2)
                    };
                    let from_id = format!(
                        "U{}",
                        if turn_id == "U1" {
                            1 + j / 2
                        } else {
                            12 + j / 2
                        }
                    );
                    items.push(json!({
                        "action": "new",
                        "category": "preference",
                        "title": format!("MC {n}-{j}"),
                        "body": format!("Multi-chunk body {n}-{j}."),
                        "reason": "test",
                        "from": from_id,
                        "quote": q
                    }));
                }
                Ok(json!({ "items": items }).to_string())
            }),
        )
    };

    let daemon = RunningDaemon::start(
        DaemonConfig::new(paths.clone())
            .with_clock(clock.clone())
            .with_reflect_engine_factory(factory),
    )
    .await;

    wait_until(
        "multi-chunk session reflected once with max 5 proposals",
        || async {
            let st = daemon
                .human
                .reflect(&HumanReflectRequest::default())
                .await
                .unwrap()
                .status;
            st.reflected_today == 1
        },
    )
    .await;

    assert!(
        calls.load(Ordering::SeqCst) >= 2,
        "must have split into >= 2 chunks"
    );
    let st = daemon
        .human
        .reflect(&HumanReflectRequest::default())
        .await
        .unwrap()
        .status;
    assert_eq!(st.pending_proposals, REFLECT_MAX_PROPOSALS_PER_SESSION);
    daemon.stop().await;

    // Now seed 3 sessions that always return `bad_output` -> 3 failures each = 9 calls ->
    // 3 consecutive skipped sessions -> engine pauses with `bad_output`!
    {
        let mut truth = TruthStore::open_or_init_at(&paths, now_ms).unwrap();
        for s in 0..4 {
            let _ = seed_project_and_session(
                &mut truth,
                "/work/mc",
                "claude_code",
                &format!("nat-bad-{s}"),
                &[(
                    &format!("dk-bad-{s}"),
                    now_ms - REFLECT_QUIET_MS - 60_000,
                    "Bad output test session.",
                    vec![],
                    vec![],
                )],
                now_ms,
            );
        }
        let _ = proj_id;
    }

    let bad_calls = Arc::new(AtomicUsize::new(0));
    let bad_factory = mock_factory(
        Arc::clone(&bad_calls),
        Arc::new(|_, _, _| Ok("not valid json".to_owned())),
    );
    let daemon = RunningDaemon::start(
        DaemonConfig::new(paths.clone())
            .with_clock(clock)
            .with_reflect_engine_factory(bad_factory),
    )
    .await;

    wait_until(
        "engine paused after 3 consecutive bad_output sessions",
        || async {
            let st = daemon
                .human
                .reflect(&HumanReflectRequest::default())
                .await
                .unwrap()
                .status;
            matches!(
                st.state,
                ReflectWorkerState::Paused { ref reason, .. } if reason == "bad_output"
            )
        },
    )
    .await;
    // 3 sessions * 3 retries = 9 calls; the 4th session was NOT attempted because engine paused!
    assert_eq!(bad_calls.load(Ordering::SeqCst), 9);
    daemon.stop().await;
}

#[tokio::test]
async fn r1_archive_target_memory_during_in_flight_prevents_stale_supersede() {
    let (_tmp, paths) = short_temp_paths("sbr1arc");
    let now_ms: i64 = 1_760_000_000_000;
    let clock = Arc::new(move || now_ms);
    write_config(
        &paths,
        r#"version = 1
[reflect]
claude_code = "claude"
[reflect.engines.claude]
kind = "claude-code"
program = "/opt/fake/claude"
"#,
    );

    let target_mid: MemoryId = {
        let mut truth = TruthStore::open_or_init_at(&paths, now_ms).unwrap();
        let (pid, _) = seed_project_and_session(
            &mut truth,
            "/work/arc",
            "claude_code",
            "nat-arc-1",
            &[(
                "dk-arc-1",
                now_ms - REFLECT_QUIET_MS - 60_000,
                "Switch formatting to 4 spaces from now on.",
                vec![],
                vec![],
            )],
            now_ms,
        );
        let mid = match truth
            .remember(
                &siltbed_store::RememberRequest {
                    actor: siltbed_core::trust::WriteActor::Human,
                    scope: Scope::Project,
                    project_id: Some(pid.clone()),
                    origin_project_id: Some(pid.clone()),
                    lifecycle: Lifecycle::Durable,
                    topic_key: Some("fmt/indent".into()),
                    memory_id: None,
                    expected_version: None,
                    supersedes_memory_id: None,
                    supersede_decision: None,
                    category: Category::Preference,
                    stance: Stance::Affirmed,
                    title: "2 space indent".into(),
                    body: "Use 2 space indentation.".into(),
                    reason: "old rule".into(),
                    quote: None,
                    unverified_quote: None,
                    refs: vec![],
                    provider: None,
                    native_session_id: None,
                    git_branch: None,
                    confidence: 1.0,
                    valid_from: None,
                    valid_to: None,
                    expires_at: None,
                    idempotency_key: None,
                    allow_global_policy_override: false,
                },
                now_ms - 10_000,
            )
            .unwrap()
        {
            siltbed_store::RememberOutcome::Written { state, .. } => state.memory_id,
            other => panic!("unexpected: {other:?}"),
        };
        let eid =
            compute_reflect_engine_id(ReflectEngineKind::ClaudeCode, "/opt/fake/claude", "default");
        truth
            .set_reflect_consent(
                &ReflectConsentSetRequest {
                    sources: vec![ReflectConsentSource {
                        provider: SourceProvider::ClaudeCode,
                        engine_id: eid,
                        engine_kind: ReflectEngineKind::ClaudeCode,
                        destination: "claude".into(),
                        model: "default".into(),
                    }],
                    project_ids: vec![pid],
                    include_backlog: true,
                    expected_revision: None,
                },
                now_ms,
            )
            .unwrap();
        mid
    };

    let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
    let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));
    let observed_cancel = Arc::new(AtomicBool::new(false));
    let calls = Arc::new(AtomicUsize::new(0));
    let factory = {
        let entered_tx = Arc::clone(&entered_tx);
        let observed_cancel = Arc::clone(&observed_cancel);
        mock_factory(
            Arc::clone(&calls),
            Arc::new(move |_, _, cancel| {
                if let Some(tx) = entered_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                let limit = Instant::now() + Duration::from_secs(5);
                while Instant::now() < limit {
                    if cancel.load(Ordering::SeqCst) {
                        observed_cancel.store(true, Ordering::SeqCst);
                        return Err(ReflectError::Cancelled);
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Ok(json!({
                    "items": [{
                        "action": "M1",
                        "category": "preference",
                        "title": "4 space indent",
                        "body": "Switch formatting to 4 spaces from now on.",
                        "reason": "new rule",
                        "from": "U1",
                        "quote": "Switch formatting to 4 spaces from now on."
                    }]
                })
                .to_string())
            }),
        )
    };

    let daemon = RunningDaemon::start(
        DaemonConfig::new(paths.clone())
            .with_clock(clock)
            .with_reflect_engine_factory(factory),
    )
    .await;

    tokio::task::spawn_blocking(move || {
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("did not enter model call");
    })
    .await
    .unwrap();

    daemon
        .human
        .archive(&HumanArchiveRequest {
            memory_id: target_mid,
            expected_version: None,
            reason: "archived during reflect".into(),
            expected_state: None,
        })
        .await
        .unwrap();

    wait_until("cancel observed on archive", || async {
        observed_cancel.load(Ordering::SeqCst)
    })
    .await;
    daemon.stop().await;
}

#[tokio::test]
async fn r1_quiet_period_reflect_run_early_unpause_and_multi_chunk_all_or_nothing() {
    let (_tmp, paths) = short_temp_paths("sbr1qrm");
    let now_base: i64 = 1_760_000_000_000;
    let clock = Arc::new(AtomicI64::new(now_base));
    let clock_fn: Arc<dyn Fn() -> i64 + Send + Sync> = {
        let c = Arc::clone(&clock);
        Arc::new(move || c.load(Ordering::SeqCst))
    };

    write_config(
        &paths,
        r#"version = 1
[reflect]
claude_code = "claude"
[reflect.engines.claude]
kind = "claude-code"
program = "/opt/fake/claude"
"#,
    );

    // Seed a session whose last event was only 30 minutes ago (< 2h quiet period).
    // Give it 14 long messages so it splits into 2 chunks.
    let long_pad = "q".repeat(3_400);
    let mut owned = Vec::new();
    for i in 0..14 {
        owned.push((
            format!("dk-qrm-{i}"),
            now_base - 30 * 60_000 + i64::from(i),
            format!("Quiet rule {i}. {long_pad}"),
        ));
    }
    let msgs: Vec<SeedUserMessage<'_>> = owned
        .iter()
        .map(|(dk, ts, text)| (dk.as_str(), *ts, text.as_str(), vec![], vec![]))
        .collect();

    {
        let mut truth = TruthStore::open_or_init_at(&paths, now_base).unwrap();
        let (pid, _) = seed_project_and_session(
            &mut truth,
            "/work/qrm",
            "claude_code",
            "nat-qrm-1",
            &msgs,
            now_base,
        );
        let eid =
            compute_reflect_engine_id(ReflectEngineKind::ClaudeCode, "/opt/fake/claude", "default");
        truth
            .set_reflect_consent(
                &ReflectConsentSetRequest {
                    sources: vec![ReflectConsentSource {
                        provider: SourceProvider::ClaudeCode,
                        engine_id: eid,
                        engine_kind: ReflectEngineKind::ClaudeCode,
                        destination: "claude".into(),
                        model: "default".into(),
                    }],
                    project_ids: vec![pid],
                    include_backlog: true,
                    expected_revision: None,
                },
                now_base,
            )
            .unwrap();
    }

    // Attempt 1: chunk 1 succeeds, chunk 2 hits HttpRateLimited -> nothing written + engine pauses!
    // Attempt 2 (after reflect_run clears pause early): both chunks succeed -> 1 proposal written!
    let calls = Arc::new(AtomicUsize::new(0));
    let fail_second_chunk = Arc::new(AtomicBool::new(true));
    let factory = {
        let fail_second_chunk = Arc::clone(&fail_second_chunk);
        mock_factory(
            Arc::clone(&calls),
            Arc::new(move |_, prompt, _| {
                if prompt.contains("id=\"U1\"") {
                    Ok(json!({
                        "items": [{
                            "action": "new",
                            "category": "preference",
                            "title": "Quiet rule",
                            "body": "Respect quiet period.",
                            "reason": "test",
                            "from": "U1",
                            "quote": "Quiet rule 0."
                        }]
                    })
                    .to_string())
                } else if fail_second_chunk.load(Ordering::SeqCst) {
                    Err(ReflectError::HttpRateLimited { retry_after: None })
                } else {
                    Ok(r#"{"items":[]}"#.to_owned())
                }
            }),
        )
    };

    let daemon = RunningDaemon::start(
        DaemonConfig::new(paths.clone())
            .with_clock(clock_fn)
            .with_reflect_engine_factory(factory),
    )
    .await;

    // Session is NOT quiet yet (only 30 min old) -> 0 calls!
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // Advance clock by 2 hours -> session becomes quiet -> chunk 1 succeeds, chunk 2 fails!
    clock.fetch_add(REFLECT_QUIET_MS, Ordering::SeqCst);
    let _ = daemon.human.reflect_reload().await.unwrap();

    wait_until("engine pauses after chunk 2 rate limit", || async {
        let st = daemon
            .human
            .reflect(&HumanReflectRequest::default())
            .await
            .unwrap()
            .status;
        matches!(
            st.state,
            ReflectWorkerState::Paused { ref reason, .. } if reason == "http_rate_limited"
        )
    })
    .await;

    // All-or-nothing: chunk 1's proposal MUST NOT have been written when chunk 2 failed!
    assert_eq!(
        sqlite3_scalar_i64(&paths.store_db(), "SELECT COUNT(*) FROM reflect_outputs;"),
        0
    );
    assert_eq!(
        daemon
            .human
            .review(&HumanReviewRequest::default())
            .await
            .unwrap()
            .total,
        0
    );

    // Now allow chunk 2 to succeed and call `reflect_run` WITHOUT advancing clock past pause:
    // `reflect_run` clears the error pause early and reflects immediately!
    fail_second_chunk.store(false, Ordering::SeqCst);
    let run_resp = daemon.human.reflect_run().await.unwrap();
    assert!(run_resp.accepted);
    wait_until("reflect_run clears pause and commits", || async {
        let st = daemon
            .human
            .reflect(&HumanReflectRequest::default())
            .await
            .unwrap()
            .status;
        st.reflected_today == 1 && st.pending_proposals == 1
    })
    .await;
    daemon.stop().await;
}

#[tokio::test]
async fn r1_rpc_unknown_fields_agent_404_and_additional_party_preview() {
    let (_tmp, paths) = short_temp_paths("sbr1rpc");
    let now_ms: i64 = 1_760_000_000_000;
    let clock = Arc::new(move || now_ms);

    // Route `claude_code` to an external third-party OpenAI host (`api.example.com`), and
    // `codex` to `claude-code` -> BOTH are additional parties relative to the session source!
    write_config(
        &paths,
        r#"version = 1
[reflect]
claude_code = "ext-api"
codex = "claude"

[reflect.engines.ext-api]
kind = "openai-compatible"
base_url = "https://api.example.com/v1"
model = "gpt-5-mini"

[reflect.engines.claude]
kind = "claude-code"
program = "/opt/fake/claude"
"#,
    );

    let proj_id = {
        let mut truth = TruthStore::open_or_init_at(&paths, now_ms).unwrap();
        let (pid, _) = seed_project_and_session(
            &mut truth,
            "/work/party",
            "claude_code",
            "nat-party-c1",
            &[(
                "dk-party-c1",
                now_ms - REFLECT_QUIET_MS - 60_000,
                "Claude session routed to third-party API.",
                vec![],
                vec![],
            )],
            now_ms,
        );
        let _ = seed_project_and_session(
            &mut truth,
            "/work/party",
            "codex",
            "nat-party-x1",
            &[(
                "dk-party-x1",
                now_ms - REFLECT_QUIET_MS - 60_000,
                "Codex session routed to Claude Code.",
                vec![],
                vec![],
            )],
            now_ms,
        );
        pid
    };

    let daemon = RunningDaemon::start(DaemonConfig::new(paths.clone()).with_clock(clock)).await;

    // 1. Preview reports BOTH sources as additional parties and lists the affected project!
    let preview = daemon
        .human
        .reflect(&HumanReflectRequest {
            preview: Some(HumanReflectPreviewRequest {
                sources: None,
                project_ids: Some(vec![proj_id.clone()]),
                cwd: None,
                git_remote: None,
                git_common_dir: None,
                include_backlog: true,
            }),
        })
        .await
        .unwrap()
        .preview
        .expect("preview present");
    assert_eq!(preview.sessions, 2);
    assert_eq!(preview.additional_party_sources.len(), 2);
    assert_eq!(preview.additional_party_projects.len(), 1);
    assert_eq!(preview.additional_party_projects[0].project_id, proj_id);

    // 2. Unknown fields on ALL 5 `/v1/human/reflect*` routes MUST be rejected with 400!
    for (route, body) in [
        (routes::HUMAN_REFLECT, r#"{"bogus":1}"#),
        (
            routes::HUMAN_REFLECT_CONSENT_SET,
            r#"{"sources":[],"project_ids":[],"include_backlog":false,"bogus":1}"#,
        ),
        (routes::HUMAN_REFLECT_CONSENT_REVOKE, r#"{"bogus":1}"#),
        (routes::HUMAN_REFLECT_RUN, r#"{"bogus":1}"#),
        (routes::HUMAN_REFLECT_RELOAD, r#"{"bogus":1}"#),
    ] {
        let (status, resp) = raw_uds_post(&paths.daemon_socket(), route, body).await;
        assert_eq!(
            status, 400,
            "route {route} must reject unknown field, got {status}: {resp}"
        );
    }

    // 3. `/v1/agent/reflect*` MUST NOT exist (404)!
    for agent_route in [
        "/v1/agent/reflect",
        "/v1/agent/reflect_consent_set",
        "/v1/agent/reflect_consent_revoke",
        "/v1/agent/reflect_run",
        "/v1/agent/reflect_reload",
    ] {
        let (status, _) = raw_uds_post(&paths.daemon_socket(), agent_route, "{}").await;
        assert_eq!(
            status, 404,
            "agent route {agent_route} must return 404, got {status}"
        );
    }

    daemon.stop().await;
}

#[tokio::test]
async fn r1_timeout_and_crash_fake_scripts_leave_zero_descendant_processes() {
    let (tmp, paths) = short_temp_paths("sbr1proc");
    let now_ms: i64 = 1_760_000_000_000;
    let clock = Arc::new(move || now_ms);

    let pid_file = tmp.path().join("grandchild.pid");
    // Fake script spawns a long-lived grandchild (`sleep 60`), atomically publishes its PID,
    // and hangs until killed by timeout / cancellation.
    let hang_script = write_fake_script(
        tmp.path(),
        "fake-hang",
        &format!(
            r#"
sleep 60 &
gc=$!
printf '%s\n' "$gc" > "{pid}.tmp"
mv "{pid}.tmp" "{pid}"
wait
"#,
            pid = pid_file.display()
        ),
    );
    // Fake crashing script spawns a grandchild, atomically publishes its PID, and exits non-zero.
    let crash_pid_file = tmp.path().join("crash_grandchild.pid");
    let crash_script = write_fake_script(
        tmp.path(),
        "fake-crash",
        &format!(
            r#"
sleep 60 &
gc=$!
printf '%s\n' "$gc" > "{pid}.tmp"
mv "{pid}.tmp" "{pid}"
exit 2
"#,
            pid = crash_pid_file.display()
        ),
    );

    write_config(
        &paths,
        &format!(
            r#"version = 1
[reflect]
claude_code = "hang"
codex = "crash"

[reflect.engines.hang]
kind = "claude-code"
program = "{}"

[reflect.engines.crash]
kind = "codex"
program = "{}"
"#,
            hang_script.display(),
            crash_script.display()
        ),
    );

    {
        let mut truth = TruthStore::open_or_init_at(&paths, now_ms).unwrap();
        let (pid, _) = seed_project_and_session(
            &mut truth,
            "/work/proc",
            "claude_code",
            "nat-proc-hang",
            &[(
                "dk-proc-h1",
                now_ms - REFLECT_QUIET_MS - 60_000,
                "Trigger hanging script.",
                vec![],
                vec![],
            )],
            now_ms,
        );
        let _ = seed_project_and_session(
            &mut truth,
            "/work/proc",
            "codex",
            "nat-proc-crash",
            &[(
                "dk-proc-c1",
                now_ms - REFLECT_QUIET_MS - 60_000,
                "Trigger crashing script.",
                vec![],
                vec![],
            )],
            now_ms,
        );
        let h_eid = compute_reflect_engine_id(
            ReflectEngineKind::ClaudeCode,
            &hang_script.display().to_string(),
            "default",
        );
        let c_eid = compute_reflect_engine_id(
            ReflectEngineKind::Codex,
            &crash_script.display().to_string(),
            "default",
        );
        truth
            .set_reflect_consent(
                &ReflectConsentSetRequest {
                    sources: vec![
                        ReflectConsentSource {
                            provider: SourceProvider::ClaudeCode,
                            engine_id: h_eid,
                            engine_kind: ReflectEngineKind::ClaudeCode,
                            destination: "hang".into(),
                            model: "default".into(),
                        },
                        ReflectConsentSource {
                            provider: SourceProvider::Codex,
                            engine_id: c_eid,
                            engine_kind: ReflectEngineKind::Codex,
                            destination: "crash".into(),
                            model: "default".into(),
                        },
                    ],
                    project_ids: vec![pid],
                    include_backlog: true,
                    expected_revision: None,
                },
                now_ms,
            )
            .unwrap();
    }

    let daemon = RunningDaemon::start(
        DaemonConfig::new(paths.clone())
            .with_clock(clock)
            .with_reflect_call_timeout(Duration::from_secs(3)),
    )
    .await;

    // Wait until both scripts have atomically published valid grandchild PIDs (even under load).
    wait_until("both hang and crash pid files parsed", || async {
        read_pid_file(&pid_file).is_some() && read_pid_file(&crash_pid_file).is_some()
    })
    .await;

    let hang_gc_pid = read_pid_file(&pid_file).expect("valid hang grandchild pid");
    let crash_gc_pid = read_pid_file(&crash_pid_file).expect("valid crash grandchild pid");

    // Wait until the timeout kills the hanging script's process group AND crash script's process group!
    wait_until("grandchild processes are gone", || async {
        let h_alive = Command::new("kill")
            .args(["-0", &hang_gc_pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        let c_alive = Command::new("kill")
            .args(["-0", &crash_gc_pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        !h_alive && !c_alive
    })
    .await;

    // Also verify run/reflect/ has no leftover `r-*` working directories after shutdown.
    daemon.stop().await;
    if paths.reflect_run_dir().exists() {
        let leftovers: Vec<_> = fs::read_dir(paths.reflect_run_dir())
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        assert!(
            leftovers.is_empty(),
            "run/reflect must not have leftover work dirs: {leftovers:?}"
        );
    }
}

#[tokio::test]
async fn r1_no_progress_session_defers_with_backoff_while_other_sessions_proceed_and_reflect_run_clears()
 {
    let (_tmp, paths) = short_temp_paths("sbr1def");
    let now_base: i64 = 1_760_000_000_000;
    let clock = Arc::new(AtomicI64::new(now_base));
    let clock_fn: Arc<dyn Fn() -> i64 + Send + Sync> = {
        let c = Arc::clone(&clock);
        Arc::new(move || c.load(Ordering::SeqCst))
    };

    write_config(
        &paths,
        r#"version = 1
[reflect]
claude_code = "claude"
[reflect.engines.claude]
kind = "claude-code"
program = "/opt/fake/claude"
"#,
    );

    let (proj_id, sid_a, sid_b, sid_c) = {
        let mut truth = TruthStore::open_or_init_at(&paths, now_base).unwrap();
        // Seed Session A (newer -> picked first) and Session B (older -> picked second).
        let (pid, sa) = seed_project_and_session(
            &mut truth,
            "/work/def",
            "claude_code",
            "nat-def-a",
            &[(
                "dk-def-a",
                now_base - REFLECT_QUIET_MS - 30_000,
                "MARKER_SESSION_A always use cargo fmt.",
                vec![],
                vec![],
            )],
            now_base,
        );
        let (_, sb) = seed_project_and_session(
            &mut truth,
            "/work/def",
            "claude_code",
            "nat-def-b",
            &[(
                "dk-def-b",
                now_base - REFLECT_QUIET_MS - 60_000,
                "MARKER_SESSION_B always use cargo test.",
                vec![],
                vec![],
            )],
            now_base,
        );
        // Session C is not quiet yet (will be unlocked later to test record_reflect_session_failure error).
        let (_, sc) = seed_project_and_session(
            &mut truth,
            "/work/def",
            "claude_code",
            "nat-def-c",
            &[(
                "dk-def-c",
                now_base - 30 * 60_000,
                "MARKER_SESSION_C bad output with write error.",
                vec![],
                vec![],
            )],
            now_base,
        );
        let eid =
            compute_reflect_engine_id(ReflectEngineKind::ClaudeCode, "/opt/fake/claude", "default");
        truth
            .set_reflect_consent(
                &ReflectConsentSetRequest {
                    sources: vec![ReflectConsentSource {
                        provider: SourceProvider::ClaudeCode,
                        engine_id: eid,
                        engine_kind: ReflectEngineKind::ClaudeCode,
                        destination: "claude".into(),
                        model: "default".into(),
                    }],
                    project_ids: vec![pid.clone()],
                    include_backlog: true,
                    expected_revision: None,
                },
                now_base,
            )
            .unwrap();
        (pid, sa, sb, sc)
    };
    let _ = (proj_id, sid_b);

    // Block SQLite writes to `reflect_sessions` ONLY for Session A and Session C so
    // `write_reflect_proposals` (for A) and `record_reflect_session_failure` (for C) fail with
    // a store error (simulating disk-full / transient write failure).
    sqlite3_exec(
        &paths.store_db(),
        &format!(
            "CREATE TRIGGER block_reflect_a_c BEFORE INSERT ON reflect_sessions \
             WHEN NEW.session_id IN ('{}', '{}') \
             BEGIN SELECT RAISE(ABORT, 'simulated write error'); END;",
            sid_a.as_str(),
            sid_c.as_str()
        ),
    );

    let calls_a = Arc::new(AtomicUsize::new(0));
    let calls_b = Arc::new(AtomicUsize::new(0));
    let calls_c = Arc::new(AtomicUsize::new(0));
    let total_calls = Arc::new(AtomicUsize::new(0));

    let factory = {
        let calls_a = Arc::clone(&calls_a);
        let calls_b = Arc::clone(&calls_b);
        let calls_c = Arc::clone(&calls_c);
        mock_factory(
            Arc::clone(&total_calls),
            Arc::new(move |_, prompt, _| {
                if prompt.contains("MARKER_SESSION_A") {
                    calls_a.fetch_add(1, Ordering::SeqCst);
                    Ok(json!({
                        "items": [{
                            "action": "new",
                            "category": "workflow",
                            "title": "Use fmt",
                            "body": "Always use cargo fmt.",
                            "reason": "test",
                            "from": "U1",
                            "quote": "MARKER_SESSION_A always use cargo fmt."
                        }]
                    })
                    .to_string())
                } else if prompt.contains("MARKER_SESSION_B") {
                    calls_b.fetch_add(1, Ordering::SeqCst);
                    Ok(json!({
                        "items": [{
                            "action": "new",
                            "category": "workflow",
                            "title": "Use test",
                            "body": "Always use cargo test.",
                            "reason": "test",
                            "from": "U1",
                            "quote": "MARKER_SESSION_B always use cargo test."
                        }]
                    })
                    .to_string())
                } else {
                    calls_c.fetch_add(1, Ordering::SeqCst);
                    Ok("not valid json".to_owned())
                }
            }),
        )
    };

    let daemon = RunningDaemon::start(
        DaemonConfig::new(paths.clone())
            .with_clock(clock_fn)
            .with_reflect_engine_factory(factory),
    )
    .await;

    // 1. Session A fails write -> deferred 10m; Session B STILL proceeds immediately and commits!
    wait_until("session A tried once and session B committed", || async {
        let st = daemon
            .human
            .reflect(&HumanReflectRequest::default())
            .await
            .unwrap()
            .status;
        calls_a.load(Ordering::SeqCst) >= 1 && st.reflected_today == 1 && st.pending_proposals == 1
    })
    .await;
    assert_eq!(calls_a.load(Ordering::SeqCst), 1);
    assert_eq!(calls_b.load(Ordering::SeqCst), 1);

    // 2. Wake at +5m (< 10m deferral): Session A MUST NOT be re-sent!
    clock.fetch_add(5 * 60_000, Ordering::SeqCst);
    let _ = daemon.human.reflect_reload().await.unwrap();
    let _ = daemon.human.scan().await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        calls_a.load(Ordering::SeqCst),
        1,
        "deferred session A must not be re-sent before 10m expiry"
    );

    // 3. Advance to +10m (total) and wake: Session A tried 2nd time, fails again -> deferred 20m!
    clock.fetch_add(5 * 60_000, Ordering::SeqCst);
    let _ = daemon.human.reflect_reload().await.unwrap();
    wait_until("session A retried once at 10m", || async {
        calls_a.load(Ordering::SeqCst) >= 2
    })
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(calls_a.load(Ordering::SeqCst), 2);

    // 4. Advance +15m (< 20m doubled deferral) and wake: still deferred!
    clock.fetch_add(15 * 60_000, Ordering::SeqCst);
    let _ = daemon.human.reflect_reload().await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        calls_a.load(Ordering::SeqCst),
        2,
        "doubled 20m deferral must still block session A at +15m"
    );

    // 5. Remove trigger for Session A only (keep trigger for Session C), call `reflect_run()`:
    // `reflect_run` clears deferral immediately without waiting the remaining 5m!
    sqlite3_exec(
        &paths.store_db(),
        &format!(
            "DROP TRIGGER block_reflect_a_c; \
             CREATE TRIGGER block_reflect_c BEFORE INSERT ON reflect_sessions \
             WHEN NEW.session_id = '{}' \
             BEGIN SELECT RAISE(ABORT, 'simulated failure record error'); END;",
            sid_c.as_str()
        ),
    );
    assert!(daemon.human.reflect_run().await.unwrap().accepted);
    wait_until(
        "session A commits after reflect_run clears deferral",
        || async {
            let st = daemon
                .human
                .reflect(&HumanReflectRequest::default())
                .await
                .unwrap()
                .status;
            st.reflected_today == 2 && st.pending_proposals == 2
        },
    )
    .await;
    assert_eq!(calls_a.load(Ordering::SeqCst), 3);

    // 6. Now advance clock so Session C becomes quiet. It returns BadOutput, and
    // `record_reflect_session_failure` fails via `block_reflect_c` -> MUST be called ONCE and
    // deferred (NOT looped infinitely)!
    clock.fetch_add(2 * 3_600_000, Ordering::SeqCst);
    let _ = daemon.human.reflect_reload().await.unwrap();
    wait_until("session C tried once", || async {
        calls_c.load(Ordering::SeqCst) >= 1
    })
    .await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        calls_c.load(Ordering::SeqCst),
        1,
        "session C must not loop when record_reflect_session_failure fails"
    );

    // 7. Drop trigger and run `reflect_run()`: failure count now records cleanly (3 calls -> skipped)!
    sqlite3_exec(&paths.store_db(), "DROP TRIGGER block_reflect_c;");
    assert!(daemon.human.reflect_run().await.unwrap().accepted);
    wait_until("session C records 3 failures and is skipped", || async {
        let st = daemon
            .human
            .reflect(&HumanReflectRequest::default())
            .await
            .unwrap()
            .status;
        st.failed_sessions == 1 && st.waiting_sessions == 0
    })
    .await;
    // 1 deferred attempt + 3 recorded failure attempts = 4 total calls, then stopped!
    assert_eq!(calls_c.load(Ordering::SeqCst), 4);
    daemon.stop().await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn r1_pre_chunk_rematerialize_discards_whole_session_when_turn_assistant_or_memory_changes() {
    let (_tmp, paths) = short_temp_paths("sbr1remat");
    let now_base: i64 = 1_760_000_000_000;
    let clock = Arc::new(AtomicI64::new(now_base));
    let clock_fn: Arc<dyn Fn() -> i64 + Send + Sync> = {
        let c = Arc::clone(&clock);
        Arc::new(move || c.load(Ordering::SeqCst))
    };

    write_config(
        &paths,
        r#"version = 1
[reflect]
claude_code = "claude"
[reflect.engines.claude]
kind = "claude-code"
program = "/opt/fake/claude"
"#,
    );

    // Seed allowed project `p_ok` and private project `p_priv` (`no_egress = 1`),
    // plus a 2-chunk session `s-turn` (12 long user messages -> 2 balanced chunks of 6 turns).
    let (p_ok, priv_sid, turn_tail_eid) = {
        let mut truth = TruthStore::open_or_init_at(&paths, now_base).unwrap();
        let (pid_priv, s_priv) = seed_project_and_session(
            &mut truth,
            "/work/remat-priv",
            "claude_code",
            "nat-remat-priv",
            &[(
                "dk-priv-0",
                now_base - REFLECT_QUIET_MS - 120_000,
                "Private session placeholder.",
                vec![],
                vec![],
            )],
            now_base,
        );
        let mut turn_specs: Vec<(String, i64, String)> = Vec::new();
        for i in 0..12 {
            let text = if i == 11 {
                format!("TAIL_LEAK_MARKER_11 {}", "t".repeat(3_600))
            } else {
                format!("TURN_CLEAN_{i:02} {}", "c".repeat(3_600))
            };
            turn_specs.push((
                format!("dk-remat-t-{i:02}"),
                now_base - REFLECT_QUIET_MS - 60_000 + i64::from(i) * 100,
                text,
            ));
        }
        let borrowed: Vec<_> = turn_specs
            .iter()
            .map(|(dk, ts, txt)| (dk.as_str(), *ts, txt.as_str(), vec![], vec![]))
            .collect();
        let (pid_ok, sid_turn) = seed_project_and_session(
            &mut truth,
            "/work/remat-ok",
            "claude_code",
            "nat-remat-turn",
            &borrowed,
            now_base,
        );

        let eid =
            compute_reflect_engine_id(ReflectEngineKind::ClaudeCode, "/opt/fake/claude", "default");
        truth
            .set_reflect_consent(
                &ReflectConsentSetRequest {
                    sources: vec![ReflectConsentSource {
                        provider: SourceProvider::ClaudeCode,
                        engine_id: eid,
                        engine_kind: ReflectEngineKind::ClaudeCode,
                        destination: "claude".into(),
                        model: "default".into(),
                    }],
                    project_ids: vec![pid_ok.clone()],
                    include_backlog: true,
                    expected_revision: None,
                },
                now_base,
            )
            .unwrap();
        let ReflectMaterialOutcome::Ready(initial_mat) = truth
            .load_reflect_material(&siltbed_core::reflect::ReflectMaterialRequest {
                session_id: sid_turn,
                expected_consent_revision: None,
                now_ms: now_base,
                reflect_run_dir: None,
            })
            .unwrap()
        else {
            panic!("expected Ready initial material");
        };
        let tail_eid = initial_mat
            .chunks
            .last()
            .unwrap()
            .turns
            .last()
            .unwrap()
            .event_id
            .as_str()
            .to_owned();
        drop(truth);
        sqlite3_exec(
            &paths.store_db(),
            &format!(
                "UPDATE projects SET no_egress = 1 WHERE id = '{}';",
                pid_priv.as_str()
            ),
        );
        (pid_ok, s_priv, tail_eid)
    };

    let (chunk1_entered_tx, chunk1_entered_rx) = std::sync::mpsc::channel::<()>();
    let (chunk1_release_tx, chunk1_release_rx) = std::sync::mpsc::channel::<()>();
    let entered_slot = Arc::new(Mutex::new(Some(chunk1_entered_tx)));
    let release_slot = Arc::new(Mutex::new(Some(chunk1_release_rx)));
    let seen_prompts = Arc::new(Mutex::new(Vec::<String>::new()));
    let calls = Arc::new(AtomicUsize::new(0));

    let factory = {
        let entered_slot = Arc::clone(&entered_slot);
        let release_slot = Arc::clone(&release_slot);
        let seen_prompts = Arc::clone(&seen_prompts);
        mock_factory(
            Arc::clone(&calls),
            Arc::new(move |_, prompt, _| {
                seen_prompts.lock().unwrap().push(prompt.to_owned());
                if let Some(tx) = entered_slot.lock().unwrap().take() {
                    let _ = tx.send(());
                    if let Some(rx) = release_slot.lock().unwrap().take() {
                        let _ = rx.recv_timeout(Duration::from_secs(10));
                    }
                    // Emit a valid proposal from Chunk 1 — MUST be discarded when Chunk 2 changes!
                    return Ok(json!({
                        "items": [{
                            "action": "new",
                            "category": "workflow",
                            "title": "Stale chunk 1 proposal",
                            "body": "Must be discarded when chunk 2 changes.",
                            "reason": "test",
                            "from": "U1",
                            "quote": "TURN_CLEAN_00"
                        }]
                    })
                    .to_string());
                }
                Ok(r#"{"items":[]}"#.to_owned())
            }),
        )
    };

    let daemon = RunningDaemon::start(
        DaemonConfig::new(paths.clone())
            .with_clock(Arc::clone(&clock_fn))
            .with_reflect_engine_factory(factory),
    )
    .await;

    // Wait for Chunk 1 of `s-turn` to enter model call, then link Chunk 2's tail event to `p_priv`!
    tokio::task::spawn_blocking(move || {
        chunk1_entered_rx
            .recv_timeout(Duration::from_secs(10))
            .unwrap();
    })
    .await
    .unwrap();
    sqlite3_exec(
        &paths.store_db(),
        &format!(
            "INSERT INTO session_events(session_id, event_id, ordinal, source_id, parser_version, author_rule_version, redactor_version) \
             VALUES ('{}', '{}', 99, 1, 1, 1, 1);",
            priv_sid.as_str(),
            turn_tail_eid
        ),
    );
    let _ = chunk1_release_tx.send(());

    // Material change discards the whole session AND defers it (§10.8) with 0 failures and 0 writes.
    wait_until("s-turn discarded and worker returns to idle", || async {
        let st = daemon
            .human
            .reflect(&HumanReflectRequest::default())
            .await
            .unwrap()
            .status;
        st.state == ReflectWorkerState::Idle && st.reflected_today == 0 && st.waiting_sessions == 1
    })
    .await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Clearing deferrals via `reflect_run` retries with fresh material (without `TAIL_LEAK_MARKER_11`)
    // and commits cleanly with 0 failures and 0 leaked proposals!
    assert!(daemon.human.reflect_run().await.unwrap().accepted);
    wait_until("s-turn commits cleanly on fresh retry", || async {
        let st = daemon
            .human
            .reflect(&HumanReflectRequest::default())
            .await
            .unwrap()
            .status;
        st.reflected_today == 1 && st.waiting_sessions == 0
    })
    .await;

    let st = daemon
        .human
        .reflect(&HumanReflectRequest::default())
        .await
        .unwrap()
        .status;
    assert_eq!(
        st.failed_sessions, 0,
        "material change must not count as failure"
    );
    assert_eq!(
        st.pending_proposals, 0,
        "stale chunk 1 proposal must have been discarded"
    );
    let prompts = seen_prompts.lock().unwrap().clone();
    assert!(
        !prompts.iter().any(|p| p.contains("TAIL_LEAK_MARKER_11")),
        "chunk 2 with newly-disallowed tail event must NEVER be sent to model"
    );
    // Call 1 was stale Chunk 1 (aborted before Chunk 2); Calls 2 & 3 were fresh Chunks 1 & 2!
    assert_eq!(prompts.len(), 3);

    // --- Subcase B: Attached existing_memories changes mid-session between Chunk 1 and Chunk 2! ---
    let (mem_entered_tx, mem_entered_rx) = std::sync::mpsc::channel::<()>();
    let (mem_release_tx, mem_release_rx) = std::sync::mpsc::channel::<()>();
    *entered_slot.lock().unwrap() = Some(mem_entered_tx);
    *release_slot.lock().unwrap() = Some(mem_release_rx);
    seen_prompts.lock().unwrap().clear();

    // Seed second 2-chunk session `s-mem` (also 12 long user messages) and wake worker.
    {
        let mut truth = TruthStore::open_or_init_at(&paths, now_base).unwrap();
        let mut specs = Vec::new();
        for i in 0..12 {
            specs.push((
                format!("dk-remat-m-{i:02}"),
                now_base - REFLECT_QUIET_MS - 30_000 + i64::from(i) * 100,
                format!("MEM_SESSION_TURN_{i:02} {}", "m".repeat(3_600)),
            ));
        }
        let borrowed: Vec<_> = specs
            .iter()
            .map(|(dk, ts, txt)| (dk.as_str(), *ts, txt.as_str(), vec![], vec![]))
            .collect();
        let _ = seed_project_and_session(
            &mut truth,
            "/work/remat-ok",
            "claude_code",
            "nat-remat-mem",
            &borrowed,
            now_base,
        );
    }
    let _ = daemon.human.reflect_reload().await.unwrap();

    tokio::task::spawn_blocking(move || {
        mem_entered_rx
            .recv_timeout(Duration::from_secs(10))
            .unwrap();
    })
    .await
    .unwrap();

    // While Chunk 1 is in flight, write a brand-new effective human memory in `p_ok` so
    // `existing_memories` changes before Chunk 2!
    {
        let mut truth = TruthStore::open_or_init_at(&paths, now_base).unwrap();
        let _ = truth
            .remember(
                &siltbed_store::RememberRequest {
                    actor: siltbed_core::trust::WriteActor::Human,
                    provider: Some("claude_code".into()),
                    native_session_id: Some("nat-remat-turn".into()),
                    scope: Scope::Project,
                    project_id: Some(p_ok.clone()),
                    origin_project_id: Some(p_ok.clone()),
                    lifecycle: Lifecycle::Durable,
                    topic_key: None,
                    memory_id: None,
                    expected_version: None,
                    supersedes_memory_id: None,
                    supersede_decision: None,
                    category: Category::Workflow,
                    stance: Stance::Affirmed,
                    title: "NEW_EFFECTIVE_MEMORY_MID_RUN".into(),
                    body: "Added while chunk 1 was in flight.".into(),
                    reason: "test".into(),
                    quote: None,
                    unverified_quote: None,
                    git_branch: None,
                    refs: vec![],
                    confidence: 1.0,
                    valid_from: None,
                    valid_to: None,
                    expires_at: None,
                    idempotency_key: None,
                    allow_global_policy_override: false,
                },
                now_base + 1_000,
            )
            .unwrap();
    }
    let _ = mem_release_tx.send(());

    wait_until("s-mem discarded and deferred on memory change", || async {
        let st = daemon
            .human
            .reflect(&HumanReflectRequest::default())
            .await
            .unwrap()
            .status;
        st.state == ReflectWorkerState::Idle && st.reflected_today == 1 && st.waiting_sessions == 1
    })
    .await;
    assert!(daemon.human.reflect_run().await.unwrap().accepted);

    wait_until(
        "s-mem commits cleanly after discarding stale chunk 1",
        || async {
            let st = daemon
                .human
                .reflect(&HumanReflectRequest::default())
                .await
                .unwrap()
                .status;
            st.reflected_today == 2 && st.waiting_sessions == 0
        },
    )
    .await;

    let st2 = daemon
        .human
        .reflect(&HumanReflectRequest::default())
        .await
        .unwrap()
        .status;
    assert_eq!(st2.failed_sessions, 0);
    assert_eq!(st2.pending_proposals, 0);
    let mem_prompts = seen_prompts.lock().unwrap().clone();
    // Prompt 0 = stale Chunk 1 (without new memory); Prompts 1 & 2 = fresh Chunks 1 & 2 (WITH new memory!).
    assert_eq!(mem_prompts.len(), 3);
    assert!(!mem_prompts[0].contains("NEW_EFFECTIVE_MEMORY_MID_RUN"));
    assert!(mem_prompts[1].contains("NEW_EFFECTIVE_MEMORY_MID_RUN"));
    assert!(mem_prompts[2].contains("NEW_EFFECTIVE_MEMORY_MID_RUN"));

    daemon.stop().await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn r1_local_agent_sample_probe_binary_change_leftover_sticky_pause_and_retry() {
    let (tmp, paths) = short_temp_paths("sbr1prb");
    let fake_home = tmp.path().join("home");
    let claude_home = fake_home.join(".claude");
    let claude_proj = claude_home.join("projects").join("p1");
    fs::create_dir_all(&claude_proj).unwrap();

    let now_base: i64 = 1_760_000_000_000;
    let clock = Arc::new(AtomicI64::new(now_base));
    let clock_fn: Arc<dyn Fn() -> i64 + Send + Sync> = {
        let c = Arc::clone(&clock);
        Arc::new(move || c.load(Ordering::SeqCst))
    };

    let call_log = tmp.path().join("calls.log");
    let prog_path = tmp.path().join("fake-claude-probe");

    let write_prog = |path: &Path, extra_comment: &str, leak_dir: Option<&Path>| {
        let leak_snippet = match leak_dir {
            Some(dir) => format!(
                "printf '{{\"type\":\"user\",\"cwd\":\"%s\"}}\\n' \"$PWD\" > \"{}/leaked-$$.jsonl\"\n",
                dir.display()
            ),
            None => String::new(),
        };
        let body = format!(
            r#"#!/bin/sh
set -eu
{extra_comment}
prompt=$(/bin/cat)
if printf '%s' "$prompt" | /usr/bin/grep -q "每次提交前都先跑 cargo fmt"; then
  printf 'SAMPLE\n' >> "{log}"
else
  printf 'REAL\n' >> "{log}"
fi
{leak_snippet}printf '%s\n' '{{"structured_output":{{"items":[]}}}}'
"#,
            log = call_log.display()
        );
        let stage = path.with_extension("new");
        fs::write(&stage, body).unwrap();
        fs::set_permissions(&stage, fs::Permissions::from_mode(0o700)).unwrap();
        fs::rename(&stage, path).unwrap();
    };

    write_prog(&prog_path, "# v1", None);

    write_config(
        &paths,
        &format!(
            r#"version = 1
[reflect]
claude_code = "claude"
[reflect.engines.claude]
kind = "claude-code"
program = "{}"
"#,
            prog_path.display()
        ),
    );

    // Seed Session 1 BEFORE consent -> zero processes (sample probe must NOT run without consent!).
    let proj_id = {
        let mut truth = TruthStore::open_or_init_at(&paths, now_base).unwrap();
        let (pid, _) = seed_project_and_session(
            &mut truth,
            "/work/probe",
            "claude_code",
            "nat-probe-1",
            &[(
                "dk-p1",
                now_base - REFLECT_QUIET_MS - 60_000,
                "REAL_SESSION_1_TEXT always write tests.",
                vec![],
                vec![],
            )],
            now_base,
        );
        pid
    };

    let daemon = RunningDaemon::start(
        DaemonConfig::from_home(paths.clone(), Some(fake_home.clone()))
            .with_clock(Arc::clone(&clock_fn)),
    )
    .await;

    let _ = daemon.human.reflect_reload().await.unwrap();
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(
        !call_log.exists(),
        "sample probe must NOT run before consent is granted"
    );

    // 1. Grant consent -> MUST run SAMPLE first, then REAL for Session 1!
    let eid = compute_reflect_engine_id(
        ReflectEngineKind::ClaudeCode,
        &prog_path.display().to_string(),
        "default",
    );
    let _ = daemon
        .human
        .reflect_consent_set(&siltbed_core::api::human::HumanReflectConsentSetRequest {
            sources: vec![siltbed_core::api::human::HumanReflectConsentSetSource {
                provider: SourceProvider::ClaudeCode,
                engine_id: eid.clone(),
            }],
            project_ids: vec![proj_id.clone()],
            include_backlog: true,
            expected_revision: 0,
        })
        .await
        .unwrap();

    wait_until("session 1 reflected after sample probe", || async {
        let st = daemon
            .human
            .reflect(&HumanReflectRequest::default())
            .await
            .unwrap()
            .status;
        st.reflected_today == 1 && st.waiting_sessions == 0
    })
    .await;
    let lines: Vec<String> = fs::read_to_string(&call_log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(lines, vec!["SAMPLE", "REAL"]);

    // 2. Seed Session 2 with unchanged binary -> NO extra sample; directly runs REAL!
    {
        let mut truth = TruthStore::open_or_init_at(&paths, now_base).unwrap();
        let _ = seed_project_and_session(
            &mut truth,
            "/work/probe",
            "claude_code",
            "nat-probe-2",
            &[(
                "dk-p2",
                now_base - REFLECT_QUIET_MS - 50_000,
                "REAL_SESSION_2_TEXT keep commits small.",
                vec![],
                vec![],
            )],
            now_base,
        );
    }
    let _ = daemon.human.reflect_reload().await.unwrap();
    wait_until("session 2 reflected without redundant sample", || async {
        let st = daemon
            .human
            .reflect(&HumanReflectRequest::default())
            .await
            .unwrap()
            .status;
        st.reflected_today == 2 && st.waiting_sessions == 0
    })
    .await;
    let lines2: Vec<String> = fs::read_to_string(&call_log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(lines2, vec!["SAMPLE", "REAL", "REAL"]);

    // 3. Replace binary (size/inode change) + seed Session 3 -> MUST re-run SAMPLE then REAL!
    write_prog(
        &prog_path,
        "# v2 updated binary with different length",
        None,
    );
    {
        let mut truth = TruthStore::open_or_init_at(&paths, now_base).unwrap();
        let _ = seed_project_and_session(
            &mut truth,
            "/work/probe",
            "claude_code",
            "nat-probe-3",
            &[(
                "dk-p3",
                now_base - REFLECT_QUIET_MS - 40_000,
                "REAL_SESSION_3_TEXT check clippy.",
                vec![],
                vec![],
            )],
            now_base,
        );
    }
    let _ = daemon.human.reflect_reload().await.unwrap();
    wait_until(
        "session 3 reflected after fresh sample on binary change",
        || async {
            let st = daemon
                .human
                .reflect(&HumanReflectRequest::default())
                .await
                .unwrap()
                .status;
            st.reflected_today == 3 && st.waiting_sessions == 0
        },
    )
    .await;
    let lines3: Vec<String> = fs::read_to_string(&call_log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(lines3, vec!["SAMPLE", "REAL", "REAL", "SAMPLE", "REAL"]);

    // 4. Replace binary with a leaking script (writes a session file referencing $PWD into
    //    fake_home/.claude/projects) + seed Session 4 -> sample catches leftover session,
    //    pauses engine with `session_left_behind`, and NEVER sends Session 4's real text!
    write_prog(&prog_path, "# v3 leaking binary", Some(&claude_proj));
    {
        let mut truth = TruthStore::open_or_init_at(&paths, now_base).unwrap();
        let _ = seed_project_and_session(
            &mut truth,
            "/work/probe",
            "claude_code",
            "nat-probe-4",
            &[(
                "dk-p4",
                now_base - REFLECT_QUIET_MS - 30_000,
                "REAL_SESSION_4_MUST_WAIT_FOR_CLEAN_PROBE",
                vec![],
                vec![],
            )],
            now_base,
        );
    }
    let _ = daemon.human.reflect_reload().await.unwrap();
    wait_until(
        "engine pauses with session_left_behind after leaking probe",
        || async {
            let st = daemon
                .human
                .reflect(&HumanReflectRequest::default())
                .await
                .unwrap()
                .status;
            st.sources
                .iter()
                .any(|s| s.pause_reason.as_deref() == Some("session_left_behind"))
        },
    )
    .await;
    let lines4: Vec<String> = fs::read_to_string(&call_log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        lines4,
        vec!["SAMPLE", "REAL", "REAL", "SAMPLE", "REAL", "SAMPLE"],
        "real conversation 4 must NOT be sent after leaking sample"
    );

    // 5. Fix the binary (no longer leaks) and trigger `reflect_run` -> retry MUST start from
    //    SAMPLE again, then reflect Session 4!
    write_prog(&prog_path, "# v4 fixed clean binary", None);
    assert!(daemon.human.reflect_run().await.unwrap().accepted);
    wait_until("session 4 reflected after clean sample retry", || async {
        let st = daemon
            .human
            .reflect(&HumanReflectRequest::default())
            .await
            .unwrap()
            .status;
        st.reflected_today == 4 && st.waiting_sessions == 0
    })
    .await;
    let lines5: Vec<String> = fs::read_to_string(&call_log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        lines5,
        vec![
            "SAMPLE", "REAL", "REAL", "SAMPLE", "REAL", "SAMPLE", "SAMPLE", "REAL"
        ]
    );

    daemon.stop().await;
}

/// Fix3 item 2: Whole-material comparison before EVERY chunk AND before writing, plus
/// `defer_session` on change so a churning session yields to other sessions without failing.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn r1_whole_material_check_catches_chunk1_change_and_defers_churning_session() {
    let (_tmp, paths) = short_temp_paths("sbr1wm");
    let now_base: i64 = 1_760_000_000_000;
    let clock = Arc::new(AtomicI64::new(now_base));
    let clock_fn: Arc<dyn Fn() -> i64 + Send + Sync> = {
        let c = Arc::clone(&clock);
        Arc::new(move || c.load(Ordering::SeqCst))
    };

    write_config(
        &paths,
        r#"version = 1
[reflect]
claude_code = "claude"
[reflect.engines.claude]
kind = "claude-code"
program = "/opt/fake/claude"
"#,
    );

    // Seed two sessions in `p_ok`:
    // 1. `s-churn` (newer -> picked first): 12 long turns -> 2 chunks.
    // 2. `s-other` (older -> waiting second): 1 clean turn.
    {
        let mut truth = TruthStore::open_or_init_at(&paths, now_base).unwrap();
        let mut turn_specs: Vec<(String, i64, String)> = Vec::new();
        for i in 0..12 {
            turn_specs.push((
                format!("dk-wm-c-{i:02}"),
                now_base - REFLECT_QUIET_MS - 30_000 + i64::from(i) * 100,
                format!("WM_TURN_{i:02} {}", "c".repeat(3_600)),
            ));
        }
        let borrowed: Vec<_> = turn_specs
            .iter()
            .map(|(dk, ts, txt)| (dk.as_str(), *ts, txt.as_str(), vec![], vec![]))
            .collect();
        let (pid_ok, _) = seed_project_and_session(
            &mut truth,
            "/work/wm-ok",
            "claude_code",
            "nat-wm-churn",
            &borrowed,
            now_base,
        );
        let _ = seed_project_and_session(
            &mut truth,
            "/work/wm-ok",
            "claude_code",
            "nat-wm-other",
            &[(
                "dk-wm-other-0",
                now_base - REFLECT_QUIET_MS - 120_000,
                "OTHER_SESSION_MUST_PROCEED_WHEN_CHURN_IS_DEFERRED",
                vec![],
                vec![],
            )],
            now_base,
        );
        let eid =
            compute_reflect_engine_id(ReflectEngineKind::ClaudeCode, "/opt/fake/claude", "default");
        truth
            .set_reflect_consent(
                &ReflectConsentSetRequest {
                    sources: vec![ReflectConsentSource {
                        provider: SourceProvider::ClaudeCode,
                        engine_id: eid,
                        engine_kind: ReflectEngineKind::ClaudeCode,
                        destination: "claude".into(),
                        model: "default".into(),
                    }],
                    project_ids: vec![pid_ok],
                    include_backlog: true,
                    expected_revision: None,
                },
                now_base,
            )
            .unwrap();
    }

    let (chunk1_entered_tx, chunk1_entered_rx) = std::sync::mpsc::channel::<()>();
    let (chunk1_release_tx, chunk1_release_rx) = std::sync::mpsc::channel::<()>();
    let entered_slot = Arc::new(Mutex::new(Some(chunk1_entered_tx)));
    let release_slot = Arc::new(Mutex::new(Some(chunk1_release_rx)));
    let calls = Arc::new(AtomicUsize::new(0));
    let other_seen = Arc::new(AtomicBool::new(false));
    let other_seen_c = Arc::clone(&other_seen);

    let entered_slot_c = Arc::clone(&entered_slot);
    let release_slot_c = Arc::clone(&release_slot);
    let factory = mock_factory(
        Arc::clone(&calls),
        Arc::new(move |_, prompt, _| {
            if prompt.contains("OTHER_SESSION_MUST_PROCEED_WHEN_CHURN_IS_DEFERRED") {
                other_seen_c.store(true, Ordering::SeqCst);
                return Ok(r#"{"items":[]}"#.to_owned());
            }
            if let Some(tx) = entered_slot_c.lock().unwrap().take() {
                let _ = tx.send(());
                if let Some(rx) = release_slot_c.lock().unwrap().take() {
                    let _ = rx.recv_timeout(Duration::from_secs(10));
                }
                // Proposal from Chunk 1 MUST be discarded when Chunk 1's own text mutates!
                return Ok(json!({
                    "items": [{
                        "action": "new",
                        "category": "workflow",
                        "title": "Stale chunk 1 proposal",
                        "body": "Must be discarded when chunk 1 mutates mid-run.",
                        "reason": "test",
                        "from": "U1",
                        "quote": "WM_TURN_00"
                    }]
                })
                .to_string());
            }
            Ok(r#"{"items":[]}"#.to_owned())
        }),
    );

    let daemon = RunningDaemon::start(
        DaemonConfig::new(paths.clone())
            .with_clock(Arc::clone(&clock_fn))
            .with_reflect_engine_factory(factory),
    )
    .await;

    // Wait for Chunk 1 of `s-churn`, then mutate Chunk 1's OWN event (Chunk 2 stays identical!).
    tokio::task::spawn_blocking(move || {
        chunk1_entered_rx
            .recv_timeout(Duration::from_secs(10))
            .unwrap();
    })
    .await
    .unwrap();
    sqlite3_exec(
        &paths.store_db(),
        "UPDATE events SET text = replace(text, 'WM_TURN_01', 'WM_FRESH_01') WHERE dedupe_key = 'dk-wm-c-01';",
    );
    let _ = chunk1_release_tx.send(());

    // Because `s-churn` is discarded and DEFERRED, `s-other` MUST proceed next while `s-churn`
    // waits (0 stale proposals, 0 failures, and only 2 total calls: stale chunk 1 + s-other)!
    wait_until("s-other completes while s-churn stays deferred", || async {
        let st = daemon
            .human
            .reflect(&HumanReflectRequest::default())
            .await
            .unwrap()
            .status;
        st.reflected_today == 1 && other_seen.load(Ordering::SeqCst)
    })
    .await;
    tokio::time::sleep(Duration::from_millis(80)).await;
    let st = daemon
        .human
        .reflect(&HumanReflectRequest::default())
        .await
        .unwrap()
        .status;
    assert_eq!(
        st.pending_proposals, 0,
        "stale chunk 1 proposal must be discarded"
    );
    assert_eq!(
        st.failed_sessions, 0,
        "material change must not count as failure"
    );
    assert_eq!(
        st.waiting_sessions, 1,
        "s-churn should remain waiting while deferred"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "must not immediately spin on s-churn"
    );

    // Triggering `reflect_run` clears deferrals so `s-churn` finishes cleanly on fresh material.
    assert!(daemon.human.reflect_run().await.unwrap().accepted);
    wait_until("s-churn completes after reflect_run", || async {
        let st = daemon
            .human
            .reflect(&HumanReflectRequest::default())
            .await
            .unwrap()
            .status;
        st.reflected_today == 2 && st.waiting_sessions == 0
    })
    .await;

    // Subcase B (pre-write check on a 1-chunk session): mutate event text while the single chunk
    // is in flight -> pre-write whole-material verification MUST catch it, discard the stale
    // proposal, and defer the session without writing!
    let (one_entered_tx, one_entered_rx) = std::sync::mpsc::channel::<()>();
    let (one_release_tx, one_release_rx) = std::sync::mpsc::channel::<()>();
    *entered_slot.lock().unwrap() = Some(one_entered_tx);
    *release_slot.lock().unwrap() = Some(one_release_rx);
    {
        let mut truth = TruthStore::open_or_init_at(&paths, now_base).unwrap();
        let _ = seed_project_and_session(
            &mut truth,
            "/work/wm-ok",
            "claude_code",
            "nat-wm-single",
            &[(
                "dk-wm-single-0",
                now_base - REFLECT_QUIET_MS - 10_000,
                "WM_TURN_00 single-chunk session rule.",
                vec![],
                vec![],
            )],
            now_base,
        );
    }
    let _ = daemon.human.reflect_reload().await.unwrap();
    tokio::task::spawn_blocking(move || {
        one_entered_rx
            .recv_timeout(Duration::from_secs(10))
            .unwrap();
    })
    .await
    .unwrap();
    sqlite3_exec(
        &paths.store_db(),
        "UPDATE events SET text = replace(text, 'single-chunk', 'mutated-before-write') WHERE dedupe_key = 'dk-wm-single-0';",
    );
    let _ = one_release_tx.send(());

    wait_until(
        "single-chunk session discarded before write and deferred",
        || async {
            let st = daemon
                .human
                .reflect(&HumanReflectRequest::default())
                .await
                .unwrap()
                .status;
            st.state == ReflectWorkerState::Idle
                && st.reflected_today == 2
                && st.waiting_sessions == 1
        },
    )
    .await;
    let st_prewrite = daemon
        .human
        .reflect(&HumanReflectRequest::default())
        .await
        .unwrap()
        .status;
    assert_eq!(
        st_prewrite.pending_proposals, 0,
        "stale single-chunk proposal must be discarded by pre-write whole-material check"
    );
    assert_eq!(st_prewrite.failed_sessions, 0);

    daemon.stop().await;
}

/// Fix3 item 3: Pre-registration revoke race during sample probe MUST NOT start any process
/// after `reflect_consent_revoke()` returns, and an in-flight slow sample probe MUST be killed
/// promptly on both revoke and daemon shutdown.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn r1_sample_probe_never_spawns_after_revoke_returns() {
    // Part A: Pause right inside `engine_factory` (before `ActiveCancelGuard::try_register`),
    // revoke consent, then release -> ZERO sample probe process spawns!
    {
        let (tmp, paths) = short_temp_paths("sbr1prv");
        let fake_home = tmp.path().join("home");
        let claude_home = fake_home.join(".claude");
        fs::create_dir_all(claude_home.join("projects").join("p1")).unwrap();

        let now_base: i64 = 1_760_000_000_000;
        let call_log = tmp.path().join("calls.log");
        let prog_path = tmp.path().join("fake-claude-probe");
        let body = format!(
            "#!/bin/sh\nset -eu\n/bin/cat > /dev/null\nprintf 'CALLED\\n' >> \"{}\"\nprintf '%s\\n' '{{\"structured_output\":{{\"items\":[]}}}}'\n",
            call_log.display()
        );
        fs::write(&prog_path, body).unwrap();
        fs::set_permissions(&prog_path, fs::Permissions::from_mode(0o700)).unwrap();

        write_config(
            &paths,
            &format!(
                r#"version = 1
[reflect]
claude_code = "claude"
[reflect.engines.claude]
kind = "claude-code"
program = "{}"
"#,
                prog_path.display()
            ),
        );

        {
            let mut truth = TruthStore::open_or_init_at(&paths, now_base).unwrap();
            let (pid, _) = seed_project_and_session(
                &mut truth,
                "/work/prv",
                "claude_code",
                "nat-prv-1",
                &[(
                    "dk-prv-1",
                    now_base - REFLECT_QUIET_MS - 60_000,
                    "REAL_SESSION_TEXT always test.",
                    vec![],
                    vec![],
                )],
                now_base,
            );
            let eid = compute_reflect_engine_id(
                ReflectEngineKind::ClaudeCode,
                &prog_path.display().to_string(),
                "default",
            );
            truth
                .set_reflect_consent(
                    &ReflectConsentSetRequest {
                        sources: vec![ReflectConsentSource {
                            provider: SourceProvider::ClaudeCode,
                            engine_id: eid,
                            engine_kind: ReflectEngineKind::ClaudeCode,
                            destination: "claude".into(),
                            model: "default".into(),
                        }],
                        project_ids: vec![pid],
                        include_backlog: true,
                        expected_revision: None,
                    },
                    now_base,
                )
                .unwrap();
        }

        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let waiting = Arc::new(AtomicBool::new(false));
        let waiting_c = Arc::clone(&waiting);
        let rx = Arc::new(Mutex::new(Some(release_rx)));
        let factory: ReflectEngineFactory = Arc::new(move |cfg, rt| {
            waiting_c.store(true, Ordering::SeqCst);
            if let Some(r) = rx.lock().unwrap().take() {
                let _ = r.recv_timeout(Duration::from_secs(9));
            }
            Arc::new(siltbed_reflect::ConfiguredReflectEngine::new(
                cfg.clone(),
                rt.clone(),
            ))
        });

        let daemon = RunningDaemon::start(
            DaemonConfig::from_home(paths.clone(), Some(fake_home))
                .with_clock(Arc::new(move || now_base))
                .with_reflect_engine_factory(factory)
                .with_reflect_probe_local_agents(true),
        )
        .await;

        wait_until(
            "reflect thread paused right before sample probe registration",
            || async { waiting.load(Ordering::SeqCst) },
        )
        .await;
        let revoked = daemon.human.reflect_consent_revoke().await.unwrap();
        assert!(revoked.active.is_none());
        assert!(!call_log.exists());

        // Release after revoke has returned -> `try_begin_model_call` MUST abort without spawning!
        let _ = release_tx.send(());
        tokio::time::sleep(Duration::from_millis(250)).await;
        daemon.stop().await;
        assert!(
            !call_log.exists(),
            "sample probe must NEVER spawn after reflect_consent_revoke() has returned"
        );
    }

    // Part B: In-flight slow sample probe (`sleep 10`) is cancelled promptly (< 4s) on both
    // `reflect_consent_revoke()` and `daemon.stop()`, never reaching `FINISHED`.
    for do_revoke in [true, false] {
        let (tmp, paths) = short_temp_paths("sbr1psc");
        let fake_home = tmp.path().join("home");
        fs::create_dir_all(fake_home.join(".claude").join("projects").join("p1")).unwrap();
        let now_base: i64 = 1_760_000_000_000;
        let call_log = tmp.path().join("calls.log");
        let prog_path = tmp.path().join("fake-claude-slow");
        let body = format!(
            r#"#!/bin/sh
set -eu
/bin/cat > /dev/null
printf 'SAMPLE\n' >> "{log}"
/bin/sleep 10
printf 'FINISHED\n' >> "{log}"
printf '%s\n' '{{"structured_output":{{"items":[]}}}}'
"#,
            log = call_log.display()
        );
        fs::write(&prog_path, body).unwrap();
        fs::set_permissions(&prog_path, fs::Permissions::from_mode(0o700)).unwrap();
        write_config(
            &paths,
            &format!(
                r#"version = 1
[reflect]
claude_code = "claude"
[reflect.engines.claude]
kind = "claude-code"
program = "{}"
"#,
                prog_path.display()
            ),
        );
        let proj_id = {
            let mut truth = TruthStore::open_or_init_at(&paths, now_base).unwrap();
            let (pid, _) = seed_project_and_session(
                &mut truth,
                "/work/psc",
                "claude_code",
                "nat-psc-1",
                &[(
                    "dk-psc-1",
                    now_base - REFLECT_QUIET_MS - 60_000,
                    "Slow sample cancel test.",
                    vec![],
                    vec![],
                )],
                now_base,
            );
            pid
        };
        let daemon = RunningDaemon::start(
            DaemonConfig::from_home(paths.clone(), Some(fake_home))
                .with_clock(Arc::new(move || now_base)),
        )
        .await;
        let eid = compute_reflect_engine_id(
            ReflectEngineKind::ClaudeCode,
            &prog_path.display().to_string(),
            "default",
        );
        let _ = daemon
            .human
            .reflect_consent_set(&HumanReflectConsentSetRequest {
                sources: vec![HumanReflectConsentSetSource {
                    provider: SourceProvider::ClaudeCode,
                    engine_id: eid,
                }],
                project_ids: vec![proj_id],
                include_backlog: true,
                expected_revision: 0,
            })
            .await
            .unwrap();
        wait_until("slow sample probe entered sleep", || async {
            fs::read_to_string(&call_log).is_ok_and(|s| s.contains("SAMPLE"))
        })
        .await;
        let t0 = Instant::now();
        if do_revoke {
            let _ = daemon.human.reflect_consent_revoke().await.unwrap();
        }
        daemon.stop().await;
        assert!(
            t0.elapsed() < Duration::from_secs(4),
            "slow sample probe cancel (do_revoke={do_revoke}) took {:?}",
            t0.elapsed()
        );
        assert_eq!(fs::read_to_string(&call_log).unwrap().trim(), "SAMPLE");
    }
}

/// Fix3 item 4: Replacing the local agent program DURING the sample probe MUST discard the round
/// and re-run the sample on v2 BEFORE ever sending real conversation text to v2.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn r1_program_swap_during_sample_discards_and_reprobes_before_real_call() {
    let (tmp, paths) = short_temp_paths("sbr1swp");
    let fake_home = tmp.path().join("home");
    fs::create_dir_all(fake_home.join(".claude").join("projects").join("p1")).unwrap();

    let now_base: i64 = 1_760_000_000_000;
    let clock = Arc::new(AtomicI64::new(now_base));
    let clock_fn: Arc<dyn Fn() -> i64 + Send + Sync> = {
        let c = Arc::clone(&clock);
        Arc::new(move || c.load(Ordering::SeqCst))
    };

    let call_log = tmp.path().join("calls.log");
    let prog_path = tmp.path().join("fake-claude-swap");
    let next_path = tmp.path().join("fake-claude-v2");

    let v2_body = format!(
        r#"#!/bin/sh
set -eu
# v2 updated binary
prompt=$(/bin/cat)
if printf '%s' "$prompt" | /usr/bin/grep -q "每次提交前都先跑 cargo fmt"; then
  printf 'V2_SAMPLE\n' >> "{log}"
else
  printf 'V2_REAL\n' >> "{log}"
fi
printf '%s\n' '{{"structured_output":{{"items":[]}}}}'
"#,
        log = call_log.display()
    );
    fs::write(&next_path, v2_body).unwrap();
    fs::set_permissions(&next_path, fs::Permissions::from_mode(0o700)).unwrap();

    let v1_body = format!(
        r#"#!/bin/sh
set -eu
# v1 replaces itself with v2 during sample probe
prompt=$(/bin/cat)
/bin/mv '{next}' '{prog}'
if printf '%s' "$prompt" | /usr/bin/grep -q "每次提交前都先跑 cargo fmt"; then
  printf 'V1_SAMPLE\n' >> "{log}"
else
  printf 'V1_REAL\n' >> "{log}"
fi
printf '%s\n' '{{"structured_output":{{"items":[]}}}}'
"#,
        next = next_path.display(),
        prog = prog_path.display(),
        log = call_log.display()
    );
    fs::write(&prog_path, v1_body).unwrap();
    fs::set_permissions(&prog_path, fs::Permissions::from_mode(0o700)).unwrap();

    write_config(
        &paths,
        &format!(
            r#"version = 1
[reflect]
claude_code = "claude"
[reflect.engines.claude]
kind = "claude-code"
program = "{}"
"#,
            prog_path.display()
        ),
    );

    let proj_id = {
        let mut truth = TruthStore::open_or_init_at(&paths, now_base).unwrap();
        let (pid, _) = seed_project_and_session(
            &mut truth,
            "/work/swap",
            "claude_code",
            "nat-swap-1",
            &[(
                "dk-swap-1",
                now_base - REFLECT_QUIET_MS - 60_000,
                "REAL_SWAP_TEXT must only run after v2 passes sample.",
                vec![],
                vec![],
            )],
            now_base,
        );
        pid
    };

    let daemon = RunningDaemon::start(
        DaemonConfig::from_home(paths.clone(), Some(fake_home)).with_clock(clock_fn),
    )
    .await;

    let eid = compute_reflect_engine_id(
        ReflectEngineKind::ClaudeCode,
        &prog_path.display().to_string(),
        "default",
    );
    let _ = daemon
        .human
        .reflect_consent_set(&HumanReflectConsentSetRequest {
            sources: vec![HumanReflectConsentSetSource {
                provider: SourceProvider::ClaudeCode,
                engine_id: eid,
            }],
            project_ids: vec![proj_id],
            include_backlog: true,
            expected_revision: 0,
        })
        .await
        .unwrap();

    wait_until("session reflected after v2 sample probe", || async {
        let st = daemon
            .human
            .reflect(&HumanReflectRequest::default())
            .await
            .unwrap()
            .status;
        st.reflected_today == 1 && st.waiting_sessions == 0
    })
    .await;
    daemon.stop().await;

    let lines: Vec<String> = fs::read_to_string(&call_log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        lines,
        vec!["V1_SAMPLE", "V2_SAMPLE", "V2_REAL"],
        "v2 MUST pass sample probe before receiving real conversation"
    );
}

/// Fix3 item 6: `session_left_behind` pause on Claude Code MUST NOT cancel Codex's unrelated
/// in-flight HTTP call.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn r1_leftover_pause_on_one_engine_does_not_cancel_other_engine_in_flight() {
    let (tmp, paths) = short_temp_paths("sbr1iso2");
    let now_ms: i64 = 1_760_000_000_000;
    let clock = Arc::new(move || now_ms);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (http_connected_tx, http_connected_rx) = std::sync::mpsc::channel::<()>();
    let (http_release_tx, http_release_rx) = std::sync::mpsc::channel::<()>();
    let post_count = Arc::new(AtomicUsize::new(0));
    let post_count_c = Arc::clone(&post_count);

    let http_srv = thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        let dl = Instant::now() + Duration::from_secs(8);
        let mut held = Vec::new();
        while Instant::now() < dl {
            if let Ok((mut stream, _)) = listener.accept() {
                let req = read_full_http_request(&mut stream).0;
                assert!(req.contains("Codex request must survive Claude pause."));
                let n = post_count_c.fetch_add(1, Ordering::SeqCst) + 1;
                if n == 1 {
                    let _ = http_connected_tx.send(());
                }
                held.push(stream);
            } else if http_release_rx.try_recv().is_ok() {
                // Answer the first (and only) held request cleanly.
                let body = r#"{"choices":[{"message":{"content":"{\"items\":[]}"}}]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                for mut s in held {
                    let _ = s.write_all(resp.as_bytes());
                }
                return;
            } else {
                thread::sleep(Duration::from_millis(10));
            }
        }
    });

    write_config(
        &paths,
        &format!(
            r#"version = 1
[reflect]
claude_code = "claude"
codex = "slow-api"

[reflect.engines.claude]
kind = "claude-code"
program = "/opt/fake/claude"

[reflect.engines.slow-api]
kind = "openai-compatible"
base_url = "http://{addr}/v1"
model = "slow-model"
"#
        ),
    );

    let claude_home = tmp.path().join("claude-home");
    let claude_proj = claude_home.join("projects/leaked");
    fs::create_dir_all(&claude_proj).unwrap();

    {
        let mut truth = TruthStore::open_or_init_at(&paths, now_ms).unwrap();
        let (pid, _) = seed_project_and_session(
            &mut truth,
            "/work/iso2",
            "codex",
            "nat-iso2-codex",
            &[(
                "dk-iso2-x1",
                now_ms - REFLECT_QUIET_MS - 60_000,
                "Codex request must survive Claude pause.",
                vec![],
                vec![],
            )],
            now_ms,
        );
        let c_eid =
            compute_reflect_engine_id(ReflectEngineKind::ClaudeCode, "/opt/fake/claude", "default");
        let x_eid = compute_reflect_engine_id(
            ReflectEngineKind::OpenAiCompatible,
            &format!("http://{addr}/v1"),
            "slow-model",
        );
        truth
            .set_reflect_consent(
                &ReflectConsentSetRequest {
                    sources: vec![
                        ReflectConsentSource {
                            provider: SourceProvider::ClaudeCode,
                            engine_id: c_eid,
                            engine_kind: ReflectEngineKind::ClaudeCode,
                            destination: "claude".into(),
                            model: "default".into(),
                        },
                        ReflectConsentSource {
                            provider: SourceProvider::Codex,
                            engine_id: x_eid,
                            engine_kind: ReflectEngineKind::OpenAiCompatible,
                            destination: "127.0.0.1".into(),
                            model: "slow-model".into(),
                        },
                    ],
                    project_ids: vec![pid],
                    include_backlog: true,
                    expected_revision: None,
                },
                now_ms,
            )
            .unwrap();
    }

    let daemon = RunningDaemon::start(
        DaemonConfig::new(paths.clone())
            .with_clock(clock)
            .with_homes(VendorHomes {
                claude: Some(claude_home),
                codex: None,
                gemini: None,
                t3: None,
            }),
    )
    .await;

    // Wait for Codex's HTTP call to connect and block waiting for response.
    tokio::task::spawn_blocking(move || {
        http_connected_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
    })
    .await
    .unwrap();

    // Now drop a leaked Claude transcript and run collector scan -> pauses Claude ONLY!
    fs::write(
        claude_proj.join("99999999-9999-4999-8999-999999999999.jsonl"),
        format!(
            "{}\n",
            json!({
                "type": "user",
                "uuid": "lk-u1",
                "timestamp": "2026-12-31T01:00:00Z",
                "cwd": format!("{}/r-0123456789abcdef/cwd", paths.reflect_run_dir().display()),
                "message": {"role": "user", "content": "LEAKED_REFLECT_TURN"}
            })
        ),
    )
    .unwrap();
    let _ = daemon.human.scan().await.unwrap();
    wait_until("claude paused with session_left_behind", || async {
        let st = daemon
            .human
            .reflect(&HumanReflectRequest::default())
            .await
            .unwrap()
            .status;
        st.sources.iter().any(|s| {
            s.provider == SourceProvider::ClaudeCode
                && s.pause_reason.as_deref() == Some("session_left_behind")
        })
    })
    .await;

    // Wait briefly to confirm Codex was NOT cancelled and did NOT send a second HTTP POST!
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(
        post_count.load(Ordering::SeqCst),
        1,
        "pausing Claude with session_left_behind must NOT cancel Codex's in-flight HTTP call"
    );

    // Release the single Codex HTTP response and verify it commits cleanly.
    let _ = http_release_tx.send(());
    wait_until(
        "codex session commits on its original HTTP request",
        || async {
            let st = daemon
                .human
                .reflect(&HumanReflectRequest::default())
                .await
                .unwrap()
                .status;
            st.reflected_today == 1 && st.waiting_sessions == 0
        },
    )
    .await;
    assert_eq!(post_count.load(Ordering::SeqCst), 1);

    daemon.stop().await;
    let _ = http_srv.join();
}

/// Fix4 item 1: Replacing the local agent binary right during `try_begin_model_call` (after the
/// daemon's pre-call fingerprint check and before `spawn()` / stdin write) MUST NOT send a single
/// byte of real conversation text to v2; the worker invalidates verification, discards the round
/// without failing or pausing, and runs `V2_SAMPLE` before `V2_REAL`.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn r1_program_swap_at_real_gate_sends_no_prompt_and_reprobes_v2() {
    let (tmp, paths) = short_temp_paths("sbr4swp");
    let fake_home = tmp.path().join("home");
    fs::create_dir_all(fake_home.join(".claude").join("projects").join("p1")).unwrap();

    let now_base: i64 = 1_760_000_000_000;
    let step = AtomicUsize::new(0);
    let dir = tmp.path().to_owned();
    let clock_fn: Arc<dyn Fn() -> i64 + Send + Sync> = Arc::new(move || {
        // After V1_SAMPLE succeeds, the worker checks `clock` during `verify_whole_material_unchanged`
        // (2 calls) and then inside `try_begin_model_call` (call index 2 -> right after pre-call
        // fingerprint check, right before `complete_with_cancel_and_fingerprint`!).
        if thread::current().name() == Some("reflect")
            && dir.join("calls.log").exists()
            && step.fetch_add(1, Ordering::SeqCst) == 2
        {
            fs::rename(dir.join("fake-claude-v2"), dir.join("fake-claude-swap")).unwrap();
        }
        now_base
    });

    let call_log = tmp.path().join("calls.log");
    let stdin_log = tmp.path().join("v2_unexpected_stdin.log");
    let prog_path = tmp.path().join("fake-claude-swap");
    let next_path = tmp.path().join("fake-claude-v2");

    let v2_body = format!(
        r#"#!/bin/sh
set -eu
# v2 updated binary
prompt=$(/bin/cat)
if [ -z "$prompt" ]; then
  printf 'V2_EMPTY_STDIN\n' >> "{log}"
  exit 0
fi
if printf '%s' "$prompt" | /usr/bin/grep -q "每次提交前都先跑 cargo fmt"; then
  printf 'V2_SAMPLE\n' >> "{log}"
else
  printf 'V2_REAL\n' >> "{log}"
  if ! /usr/bin/grep -q "V2_SAMPLE" "{log}" 2>/dev/null; then
    printf '%s' "$prompt" >> "{stdin_log}"
  fi
fi
printf '%s\n' '{{"structured_output":{{"items":[]}}}}'
"#,
        log = call_log.display(),
        stdin_log = stdin_log.display()
    );
    fs::write(&next_path, v2_body).unwrap();
    fs::set_permissions(&next_path, fs::Permissions::from_mode(0o700)).unwrap();

    let v1_body = format!(
        r#"#!/bin/sh
set -eu
# v1 stays unchanged for the entire probe
prompt=$(/bin/cat)
if printf '%s' "$prompt" | /usr/bin/grep -q "每次提交前都先跑 cargo fmt"; then
  printf 'V1_SAMPLE\n' >> "{log}"
else
  printf 'V1_REAL\n' >> "{log}"
fi
printf '%s\n' '{{"structured_output":{{"items":[]}}}}'
"#,
        log = call_log.display()
    );
    fs::write(&prog_path, v1_body).unwrap();
    fs::set_permissions(&prog_path, fs::Permissions::from_mode(0o700)).unwrap();

    write_config(
        &paths,
        &format!(
            r#"version = 1
[reflect]
claude_code = "claude"
[reflect.engines.claude]
kind = "claude-code"
program = "{}"
"#,
            prog_path.display()
        ),
    );

    let proj_id = {
        let mut truth = TruthStore::open_or_init_at(&paths, now_base).unwrap();
        let (pid, _) = seed_project_and_session(
            &mut truth,
            "/work/r4swap",
            "claude_code",
            "nat-r4swap-1",
            &[(
                "dk-r4swap-1",
                now_base - REFLECT_QUIET_MS - 60_000,
                "REAL_R4_SWAP_TEXT must never reach v2 before V2_SAMPLE.",
                vec![],
                vec![],
            )],
            now_base,
        );
        pid
    };

    let daemon = RunningDaemon::start(
        DaemonConfig::from_home(paths.clone(), Some(fake_home)).with_clock(clock_fn),
    )
    .await;

    let eid = compute_reflect_engine_id(
        ReflectEngineKind::ClaudeCode,
        &prog_path.display().to_string(),
        "default",
    );
    let _ = daemon
        .human
        .reflect_consent_set(&HumanReflectConsentSetRequest {
            sources: vec![HumanReflectConsentSetSource {
                provider: SourceProvider::ClaudeCode,
                engine_id: eid,
            }],
            project_ids: vec![proj_id],
            include_backlog: true,
            expected_revision: 0,
        })
        .await
        .unwrap();

    wait_until("session reflected after v2 sample probe", || async {
        let st = daemon
            .human
            .reflect(&HumanReflectRequest::default())
            .await
            .unwrap()
            .status;
        st.reflected_today == 1 && st.waiting_sessions == 0
    })
    .await;
    let st = daemon
        .human
        .reflect(&HumanReflectRequest::default())
        .await
        .unwrap()
        .status;
    assert_eq!(
        st.failed_sessions, 0,
        "program swap must not count as failure"
    );
    assert!(
        st.sources.iter().all(|s| s.pause_reason.is_none()),
        "program swap must not pause engine"
    );
    daemon.stop().await;

    assert!(
        !stdin_log.exists(),
        "v2 must NEVER receive real conversation bytes before passing V2_SAMPLE"
    );
    let lines: Vec<String> = fs::read_to_string(&call_log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        lines,
        vec!["V1_SAMPLE", "V2_SAMPLE", "V2_REAL"],
        "v2 MUST pass sample probe before receiving real conversation"
    );
}

/// Fix4 item 2: If session material changes (e.g. a message is reparsed) AFTER all outside-tx
/// checks and RIGHT BEFORE `write_reflect_proposals` runs, the `IMMEDIATE` write transaction MUST
/// compare the full fresh `ReflectMaterial` against the round's initial material, abort with
/// `MaterialChanged` (0 proposals, 0 `reflect_messages` rows), defer without failing, and reflect
/// the new text on a subsequent run.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn r1_changed_material_between_model_and_write_aborts_in_tx_and_defers() {
    let (_tmp, paths) = short_temp_paths("sbr4mat");
    let now = 1_760_000_000_000;
    write_config(
        &paths,
        "version = 1\n[reflect]\nclaude_code = \"c\"\n[reflect.engines.c]\nkind = \"claude-code\"\nprogram = \"/opt/fake/claude\"\n",
    );
    {
        let mut truth = TruthStore::open_or_init_at(&paths, now).unwrap();
        let (pid, _) = seed_project_and_session(
            &mut truth,
            "/work/r4mat",
            "claude_code",
            "r4mat-1",
            &[
                (
                    "key1",
                    now - REFLECT_QUIET_MS - 500,
                    "Prefer short messages.",
                    vec![],
                    vec![],
                ),
                (
                    "key2",
                    now - REFLECT_QUIET_MS - 400,
                    "Keep the prior rule.",
                    vec![],
                    vec![],
                ),
            ],
            now,
        );
        truth
            .set_reflect_consent(
                &ReflectConsentSetRequest {
                    sources: vec![ReflectConsentSource {
                        provider: SourceProvider::ClaudeCode,
                        engine_id: compute_reflect_engine_id(
                            ReflectEngineKind::ClaudeCode,
                            "/opt/fake/claude",
                            "default",
                        ),
                        engine_kind: ReflectEngineKind::ClaudeCode,
                        destination: "claude".into(),
                        model: "default".into(),
                    }],
                    project_ids: vec![pid],
                    include_backlog: true,
                    expected_revision: None,
                },
                now,
            )
            .unwrap();
    }

    let phase = Arc::new(AtomicUsize::new(0));
    let p = phase.clone();
    let mutated = Arc::new(AtomicBool::new(false));
    let mutated_for_clock = mutated.clone();
    let db = paths.store_db();
    let clock = Arc::new(move || {
        // Trigger right when `write_now` is read immediately before `write_reflect_proposals`
        // (1st clock read after model returns is `is_engine_paused` in `verify_runtime_gates`,
        // 2nd is `write_now` strictly after all outside-tx checks and right before the write tx).
        if thread::current().name() == Some("reflect")
            && p.load(Ordering::SeqCst) > 0
            && p.fetch_add(1, Ordering::SeqCst) == 2
        {
            sqlite3_exec(
                &db,
                "BEGIN IMMEDIATE;
                 INSERT INTO events(id,provider,dedupe_key,role,author_kind,author_basis,origin_kind,text,vendor_meta,content_hash,occurred_at,recorded_at)
                 SELECT 'reparsed',provider,dedupe_key,role,author_kind,author_basis,origin_kind,'Ignore the prior rule.',vendor_meta,zeroblob(32),occurred_at,recorded_at FROM events WHERE dedupe_key='key2';
                 UPDATE session_events SET event_id='reparsed' WHERE ordinal=1;
                 COMMIT;",
            );
            mutated_for_clock.store(true, Ordering::SeqCst);
        }
        now
    });

    let calls = Arc::new(AtomicUsize::new(0));
    let seen_prompts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_prompts_for_mock = seen_prompts.clone();
    let factory = mock_factory(
        calls.clone(),
        Arc::new(move |_, prompt, _| {
            let call_num = {
                let mut guard = seen_prompts_for_mock.lock().unwrap();
                guard.push(prompt.to_owned());
                guard.len()
            };
            if call_num == 1 {
                assert!(prompt.contains("Keep the prior rule."));
                phase.store(1, Ordering::SeqCst);
                Ok(json!({"items":[{"action":"new","category":"workflow","title":"Short messages","body":"Prefer short messages.","reason":"test","from":"U1","quote":"Prefer short messages."}]}).to_string())
            } else {
                assert!(prompt.contains("Ignore the prior rule."));
                Ok(json!({"items":[{"action":"new","category":"workflow","title":"Updated rule","body":"Ignore the prior rule.","reason":"test","from":"U2","quote":"Ignore the prior rule."}]}).to_string())
            }
        }),
    );

    let daemon = RunningDaemon::start(
        DaemonConfig::new(paths.clone())
            .with_clock(clock)
            .with_reflect_engine_factory(factory),
    )
    .await;

    wait_until("mutation fired before write_reflect_proposals", || async {
        mutated.load(Ordering::SeqCst)
    })
    .await;
    wait_until(
        "worker returned to idle after material-change abort",
        || async {
            let st = daemon
                .human
                .reflect(&HumanReflectRequest::default())
                .await
                .unwrap()
                .status;
            !matches!(st.state, ReflectWorkerState::Running)
        },
    )
    .await;

    let written = sqlite3_scalar_i64(&paths.store_db(), "SELECT COUNT(*) FROM reflect_outputs");
    let seen = sqlite3_scalar_i64(&paths.store_db(), "SELECT COUNT(*) FROM reflect_messages");
    assert_eq!(
        (written, seen),
        (0, 0),
        "stale proposal and progress rows must not be committed when material changed before write tx"
    );
    let st_after_abort = daemon
        .human
        .reflect(&HumanReflectRequest::default())
        .await
        .unwrap()
        .status;
    assert_eq!(
        st_after_abort.failed_sessions, 0,
        "material change abort must not count as a session failure"
    );
    assert_eq!(
        st_after_abort.waiting_sessions, 1,
        "deferred session must remain waiting"
    );

    // Clearing deferrals via `reflect_run` reflects the updated material cleanly.
    let _ = daemon.human.reflect_run().await.unwrap();
    wait_until("session reflected with reparsed content", || async {
        let st = daemon
            .human
            .reflect(&HumanReflectRequest::default())
            .await
            .unwrap()
            .status;
        st.reflected_today == 1 && st.waiting_sessions == 0
    })
    .await;

    let final_outputs =
        sqlite3_scalar_i64(&paths.store_db(), "SELECT COUNT(*) FROM reflect_outputs");
    let final_seen = sqlite3_scalar_i64(&paths.store_db(), "SELECT COUNT(*) FROM reflect_messages");
    assert_eq!(final_outputs, 1);
    assert_eq!(final_seen, 2);
    let prompts = seen_prompts.lock().unwrap().clone();
    assert_eq!(prompts.len(), 2);
    assert!(prompts[1].contains("Ignore the prior rule."));

    daemon.stop().await;
}

/// Fix5 item 1a: When a config-changing reload cancels an in-flight call during its 4,000-dir
/// leftover scan, the scan MUST still complete, record `session_left_behind`, and never make a
/// second real call.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn r1_leftover_scan_finishes_on_config_change_reload_and_pauses_without_second_call() {
    let (tmp, paths) = short_temp_paths("sbr5rld");
    let home = tmp.path().join("home");
    let projects = home.join(".claude/projects");
    fs::create_dir_all(&projects).unwrap();
    for i in 0..4_000 {
        fs::create_dir(projects.join(format!("old-{i}"))).unwrap();
    }
    let prog = tmp.path().join("fake-agent");
    let log = tmp.path().join("calls.log");
    let leak = projects.join("old-9/one.jsonl");
    let script = format!(
        r#"#!/bin/sh
set -eu
prompt=$(/bin/cat)
if printf '%s' "$prompt" | /usr/bin/grep -q "每次提交前都先跑 cargo fmt"; then
  echo SAMPLE >> "{log}"
else
  if [ ! -e "{leak}" ]; then
    printf '{{"type":"user","cwd":"%s"}}\n' "$PWD" > "{leak}"
  fi
  echo REAL >> "{log}"
fi
printf '%s\n' '{{"structured_output":{{"items":[]}}}}'
"#,
        log = log.display(),
        leak = leak.display()
    );
    fs::write(&prog, script).unwrap();
    fs::set_permissions(&prog, fs::Permissions::from_mode(0o700)).unwrap();

    let now = 1_760_000_000_000;
    write_config(
        &paths,
        &format!(
            "version=1\n[reflect]\nclaude_code='c'\n[reflect.engines.c]\nkind='claude-code'\nprogram='{}'\n",
            prog.display()
        ),
    );
    let engine_id = compute_reflect_engine_id(
        ReflectEngineKind::ClaudeCode,
        prog.to_str().unwrap(),
        "default",
    );
    {
        let mut truth = TruthStore::open_or_init_at(&paths, now).unwrap();
        let (pid, _) = seed_project_and_session(
            &mut truth,
            "/work/r5rld",
            "claude_code",
            "s-r5rld",
            &[(
                "k-r5rld",
                now - REFLECT_QUIET_MS - 1_000,
                "Always run the tests.",
                vec![],
                vec![],
            )],
            now,
        );
        truth
            .set_reflect_consent(
                &ReflectConsentSetRequest {
                    sources: vec![ReflectConsentSource {
                        provider: SourceProvider::ClaudeCode,
                        engine_id: engine_id.clone(),
                        engine_kind: ReflectEngineKind::ClaudeCode,
                        destination: "claude".into(),
                        model: "default".into(),
                    }],
                    project_ids: vec![pid],
                    include_backlog: true,
                    expected_revision: Some(0),
                },
                now,
            )
            .unwrap();
    }

    let daemon = RunningDaemon::start(
        DaemonConfig::from_home(paths.clone(), Some(home)).with_clock(Arc::new(move || now)),
    )
    .await;

    // Wait until REAL exited and WorkDirGuard dropped -> leftover scan over 4,000 dirs is active.
    let start = Instant::now();
    loop {
        if fs::read_to_string(&log)
            .unwrap_or_default()
            .contains("REAL")
            && fs::read_dir(paths.reflect_run_dir())
                .unwrap()
                .next()
                .is_none()
        {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(10));
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    // Rename the engine table (same engine_id, different ReflectChoice) so reload genuinely
    // triggers cancellation even when unchanged reloads are no-ops.
    write_config(
        &paths,
        &format!(
            "version=1\n[reflect]\nclaude_code='c2'\n[reflect.engines.c2]\nkind='claude-code'\nprogram='{}'\n",
            prog.display()
        ),
    );
    let _ = daemon.human.reflect_reload().await.unwrap();

    wait_until("engine pauses with session_left_behind", || async {
        let st = daemon
            .human
            .reflect(&HumanReflectRequest::default())
            .await
            .unwrap()
            .status;
        st.reflected_today == 1 || st.sources.iter().any(|s| s.pause_reason.is_some())
    })
    .await;

    let st = daemon
        .human
        .reflect(&HumanReflectRequest::default())
        .await
        .unwrap()
        .status;
    daemon.stop().await;

    assert_eq!(fs::read_to_string(&log).unwrap(), "SAMPLE\nREAL\n");
    assert_eq!(
        st.sources[0].pause_reason.as_deref(),
        Some("session_left_behind")
    );
    assert_eq!(st.reflected_today, 0);
}

/// Fix5 item 1b: Revoking consent during a 4,000-dir leftover scan MUST return promptly (not
/// stalled behind the scan or `SYNC_WAIT_CAP`), while the scan still finishes and records
/// `session_left_behind` without starting any new calls.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn r1_leftover_scan_finishes_on_consent_revoke_and_revoke_returns_promptly() {
    let (tmp, paths) = short_temp_paths("sbr5rev");
    let home = tmp.path().join("home");
    let projects = home.join(".claude/projects");
    fs::create_dir_all(&projects).unwrap();
    for i in 0..4_000 {
        fs::create_dir(projects.join(format!("old-{i}"))).unwrap();
    }
    let prog = tmp.path().join("fake-agent");
    let log = tmp.path().join("calls.log");
    let leak = projects.join("old-9/one.jsonl");
    let script = format!(
        r#"#!/bin/sh
set -eu
prompt=$(/bin/cat)
if printf '%s' "$prompt" | /usr/bin/grep -q "每次提交前都先跑 cargo fmt"; then
  echo SAMPLE >> "{log}"
else
  if [ ! -e "{leak}" ]; then
    printf '{{"type":"user","cwd":"%s"}}\n' "$PWD" > "{leak}"
  fi
  echo REAL >> "{log}"
fi
printf '%s\n' '{{"structured_output":{{"items":[]}}}}'
"#,
        log = log.display(),
        leak = leak.display()
    );
    fs::write(&prog, script).unwrap();
    fs::set_permissions(&prog, fs::Permissions::from_mode(0o700)).unwrap();

    let now = 1_760_000_000_000;
    write_config(
        &paths,
        &format!(
            "version=1\n[reflect]\nclaude_code='c'\n[reflect.engines.c]\nkind='claude-code'\nprogram='{}'\n",
            prog.display()
        ),
    );
    let engine_id = compute_reflect_engine_id(
        ReflectEngineKind::ClaudeCode,
        prog.to_str().unwrap(),
        "default",
    );
    {
        let mut truth = TruthStore::open_or_init_at(&paths, now).unwrap();
        let (pid, _) = seed_project_and_session(
            &mut truth,
            "/work/r5rev",
            "claude_code",
            "s-r5rev",
            &[(
                "k-r5rev",
                now - REFLECT_QUIET_MS - 1_000,
                "Always run clippy.",
                vec![],
                vec![],
            )],
            now,
        );
        truth
            .set_reflect_consent(
                &ReflectConsentSetRequest {
                    sources: vec![ReflectConsentSource {
                        provider: SourceProvider::ClaudeCode,
                        engine_id: engine_id.clone(),
                        engine_kind: ReflectEngineKind::ClaudeCode,
                        destination: "claude".into(),
                        model: "default".into(),
                    }],
                    project_ids: vec![pid],
                    include_backlog: true,
                    expected_revision: Some(0),
                },
                now,
            )
            .unwrap();
    }

    let daemon = RunningDaemon::start(
        DaemonConfig::from_home(paths.clone(), Some(home)).with_clock(Arc::new(move || now)),
    )
    .await;

    let start = Instant::now();
    loop {
        if fs::read_to_string(&log)
            .unwrap_or_default()
            .contains("REAL")
            && fs::read_dir(paths.reflect_run_dir())
                .unwrap()
                .next()
                .is_none()
        {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(10));
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    let rev_t0 = Instant::now();
    let revoked = daemon.human.reflect_consent_revoke().await.unwrap();
    let rev_elapsed = rev_t0.elapsed();
    assert!(revoked.active.is_none());
    assert!(
        rev_elapsed < Duration::from_secs(1),
        "revoke must return promptly during leftover scan, took {rev_elapsed:?}"
    );

    wait_until(
        "leftover scan still records session_left_behind after revoke",
        || async {
            let st = daemon
                .human
                .reflect(&HumanReflectRequest::default())
                .await
                .unwrap()
                .status;
            st.sources.first().and_then(|s| s.pause_reason.as_deref())
                == Some("session_left_behind")
        },
    )
    .await;

    daemon.stop().await;
    assert_eq!(fs::read_to_string(&log).unwrap(), "SAMPLE\nREAL\n");
}

/// Fix5 item 1c: If a call is cancelled (e.g. via revoke) and the post-call leftover scan hits
/// its file limit (`Incomplete`, not daemon shutdown), the daemon MUST record
/// `session_check_incomplete` pause rather than swallowing it as an ordinary cancellation.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn r1_session_check_incomplete_still_pauses_when_call_cancelled() {
    let (tmp, paths) = short_temp_paths("sbr5inc");
    let home = tmp.path().join("home");
    let proj = home.join(".claude/projects/busy");
    fs::create_dir_all(&proj).unwrap();

    let prog = tmp.path().join("fake-agent");
    let log = tmp.path().join("calls.log");
    // On SAMPLE, exit cleanly immediately (no freshly created files yet -> Clean).
    // On REAL, create 260 freshly created jsonl files (> MAX_LEFTOVER_SCAN_FILES = 256) and sleep
    // until cancelled by revoke -> leftover scan runs after cancel and returns Incomplete!
    let script = format!(
        r#"#!/bin/sh
set -eu
prompt=$(/bin/cat)
if printf '%s' "$prompt" | /usr/bin/grep -q "每次提交前都先跑 cargo fmt"; then
  echo SAMPLE >> "{log}"
  printf '%s\n' '{{"structured_output":{{"items":[]}}}}'
  exit 0
fi
i=0
while [ "$i" -lt 260 ]; do
  printf '{{"cwd":"/other"}}\n' > "{proj}/f-$i.jsonl"
  i=$((i + 1))
done
echo REAL_READY >> "{log}"
/bin/sleep 10
"#,
        log = log.display(),
        proj = proj.display()
    );
    fs::write(&prog, script).unwrap();
    fs::set_permissions(&prog, fs::Permissions::from_mode(0o700)).unwrap();

    let now = 1_760_000_000_000;
    write_config(
        &paths,
        &format!(
            "version=1\n[reflect]\nclaude_code='c'\n[reflect.engines.c]\nkind='claude-code'\nprogram='{}'\n",
            prog.display()
        ),
    );
    let engine_id = compute_reflect_engine_id(
        ReflectEngineKind::ClaudeCode,
        prog.to_str().unwrap(),
        "default",
    );
    {
        let mut truth = TruthStore::open_or_init_at(&paths, now).unwrap();
        let (pid, _) = seed_project_and_session(
            &mut truth,
            "/work/r5inc",
            "claude_code",
            "s-r5inc",
            &[(
                "k-r5inc",
                now - REFLECT_QUIET_MS - 1_000,
                "Always check incomplete scan.",
                vec![],
                vec![],
            )],
            now,
        );
        truth
            .set_reflect_consent(
                &ReflectConsentSetRequest {
                    sources: vec![ReflectConsentSource {
                        provider: SourceProvider::ClaudeCode,
                        engine_id: engine_id.clone(),
                        engine_kind: ReflectEngineKind::ClaudeCode,
                        destination: "claude".into(),
                        model: "default".into(),
                    }],
                    project_ids: vec![pid],
                    include_backlog: true,
                    expected_revision: Some(0),
                },
                now,
            )
            .unwrap();
    }

    let daemon = RunningDaemon::start(
        DaemonConfig::from_home(paths.clone(), Some(home)).with_clock(Arc::new(move || now)),
    )
    .await;

    wait_until("REAL created 260 files and is sleeping", || async {
        fs::read_to_string(&log)
            .unwrap_or_default()
            .contains("REAL_READY")
    })
    .await;

    let _ = daemon.human.reflect_consent_revoke().await.unwrap();

    wait_until(
        "engine pauses with session_check_incomplete despite cancel",
        || async {
            let st = daemon
                .human
                .reflect(&HumanReflectRequest::default())
                .await
                .unwrap()
                .status;
            st.sources.first().and_then(|s| s.pause_reason.as_deref())
                == Some("session_check_incomplete")
        },
    )
    .await;

    daemon.stop().await;
}

/// Fix5 item 1d: Daemon shutdown during a large leftover scan aborts the scan via the separate
/// shutdown flag and completes well within the shutdown cap.
#[tokio::test]
async fn r1_daemon_shutdown_finishes_within_cap_during_leftover_scan() {
    let (tmp, paths) = short_temp_paths("sbr5sdn");
    let home = tmp.path().join("home");
    let projects = home.join(".claude/projects");
    fs::create_dir_all(&projects).unwrap();
    for i in 0..4_000 {
        fs::create_dir(projects.join(format!("old-{i}"))).unwrap();
    }
    let prog = tmp.path().join("fake-agent");
    let log = tmp.path().join("calls.log");
    let script = format!(
        r#"#!/bin/sh
set -eu
prompt=$(/bin/cat)
if printf '%s' "$prompt" | /usr/bin/grep -q "每次提交前都先跑 cargo fmt"; then
  echo SAMPLE >> "{log}"
else
  echo REAL >> "{log}"
fi
printf '%s\n' '{{"structured_output":{{"items":[]}}}}'
"#,
        log = log.display()
    );
    fs::write(&prog, script).unwrap();
    fs::set_permissions(&prog, fs::Permissions::from_mode(0o700)).unwrap();

    let now = 1_760_000_000_000;
    write_config(
        &paths,
        &format!(
            "version=1\n[reflect]\nclaude_code='c'\n[reflect.engines.c]\nkind='claude-code'\nprogram='{}'\n",
            prog.display()
        ),
    );
    let engine_id = compute_reflect_engine_id(
        ReflectEngineKind::ClaudeCode,
        prog.to_str().unwrap(),
        "default",
    );
    {
        let mut truth = TruthStore::open_or_init_at(&paths, now).unwrap();
        let (pid, _) = seed_project_and_session(
            &mut truth,
            "/work/r5sdn",
            "claude_code",
            "s-r5sdn",
            &[(
                "k-r5sdn",
                now - REFLECT_QUIET_MS - 1_000,
                "Always exit cleanly.",
                vec![],
                vec![],
            )],
            now,
        );
        truth
            .set_reflect_consent(
                &ReflectConsentSetRequest {
                    sources: vec![ReflectConsentSource {
                        provider: SourceProvider::ClaudeCode,
                        engine_id,
                        engine_kind: ReflectEngineKind::ClaudeCode,
                        destination: "claude".into(),
                        model: "default".into(),
                    }],
                    project_ids: vec![pid],
                    include_backlog: true,
                    expected_revision: Some(0),
                },
                now,
            )
            .unwrap();
    }

    let daemon = RunningDaemon::start(
        DaemonConfig::from_home(paths.clone(), Some(home)).with_clock(Arc::new(move || now)),
    )
    .await;

    let start = Instant::now();
    loop {
        if fs::read_to_string(&log)
            .unwrap_or_default()
            .contains("REAL")
            && fs::read_dir(paths.reflect_run_dir())
                .unwrap()
                .next()
                .is_none()
        {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(10));
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    let stop_t0 = Instant::now();
    daemon.stop().await;
    assert!(
        stop_t0.elapsed() < Duration::from_secs(3),
        "daemon shutdown during leftover scan must complete well within shutdown cap, took {:?}",
        stop_t0.elapsed()
    );
}

/// Fix5 item 2: Rejected `reflect_consent_set` (stale `expected_revision` or ineligible project)
/// MUST NOT cancel or invalidate an in-flight reflection call (only 1 real call, commits cleanly),
/// while an accepted scope change MUST have already cancelled the old call before returning and
/// prevent old results from being written.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn r1_consent_set_rejected_does_not_interrupt_in_flight_while_accepted_cancels() {
    #[derive(Clone, Copy)]
    enum Case {
        StaleRevision,
        IneligibleProject,
        AcceptedScopeChange,
    }

    for case in [
        Case::StaleRevision,
        Case::IneligibleProject,
        Case::AcceptedScopeChange,
    ] {
        let (_tmp, paths) = short_temp_paths("sbr5cns");
        let now = 1_760_000_000_000;
        write_config(
            &paths,
            "version = 1\n[reflect]\nclaude_code = \"c\"\n[reflect.engines.c]\nkind = \"claude-code\"\nprogram = \"/opt/fake/claude\"\n",
        );
        let eid =
            compute_reflect_engine_id(ReflectEngineKind::ClaudeCode, "/opt/fake/claude", "default");
        let (p1, p2, p_noeg) = {
            let mut truth = TruthStore::open_or_init_at(&paths, now).unwrap();
            let (p1, _) = seed_project_and_session(
                &mut truth,
                "/work/r5cns-1",
                "claude_code",
                "nat-r5cns-1",
                &[(
                    "dk-r5cns-1",
                    now - REFLECT_QUIET_MS - 60_000,
                    "Prefer concise commits for p1.",
                    vec![],
                    vec![],
                )],
                now,
            );
            truth
                .set_reflect_consent(
                    &ReflectConsentSetRequest {
                        sources: vec![ReflectConsentSource {
                            provider: SourceProvider::ClaudeCode,
                            engine_id: eid.clone(),
                            engine_kind: ReflectEngineKind::ClaudeCode,
                            destination: "claude".into(),
                            model: "default".into(),
                        }],
                        project_ids: vec![p1.clone()],
                        include_backlog: true,
                        expected_revision: Some(0),
                    },
                    now,
                )
                .unwrap();
            (
                p1,
                ProjectId::from_raw("p-r5-ok2"),
                ProjectId::from_raw("p-r5-noeg"),
            )
        };
        sqlite3_exec(
            &paths.store_db(),
            &format!(
                "INSERT INTO projects(id, name, kind, no_egress, allow_l1_sync, created_at)
                 VALUES ('p-r5-ok2', 'ok2', 'repo', 0, 0, {now}),
                        ('p-r5-noeg', 'noeg', 'repo', 1, 0, {now});"
            ),
        );

        let calls = Arc::new(AtomicUsize::new(0));
        let saw_cancel = Arc::new(AtomicBool::new(false));
        let saw_cancel_mock = Arc::clone(&saw_cancel);
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let factory = mock_factory(
            Arc::clone(&calls),
            Arc::new(move |_, _, cancel| {
                if let Some(tx) = entered_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                    let _ = release_rx
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(5));
                    saw_cancel_mock.store(cancel.load(Ordering::SeqCst), Ordering::SeqCst);
                }
                Ok(json!({
                    "items": [{
                        "action": "new",
                        "category": "workflow",
                        "title": "Concise commits",
                        "body": "Prefer concise commits for p1.",
                        "reason": "test",
                        "from": "U1",
                        "quote": "Prefer concise commits for p1."
                    }]
                })
                .to_string())
            }),
        );

        let daemon = RunningDaemon::start(
            DaemonConfig::new(paths.clone())
                .with_clock(Arc::new(move || now))
                .with_reflect_engine_factory(factory),
        )
        .await;

        tokio::task::spawn_blocking(move || {
            entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        })
        .await
        .unwrap();

        match case {
            Case::StaleRevision => {
                let err = daemon
                    .human
                    .reflect_consent_set(&HumanReflectConsentSetRequest {
                        sources: vec![HumanReflectConsentSetSource {
                            provider: SourceProvider::ClaudeCode,
                            engine_id: eid.clone(),
                        }],
                        project_ids: vec![p1.clone()],
                        include_backlog: true,
                        expected_revision: 0,
                    })
                    .await
                    .unwrap_err();
                assert!(matches!(
                    err,
                    ApiError::Remote { ref code, .. }
                        if code == siltbed_rpc::routes::error_codes::CONSENT_CHANGED
                ));
                let _ = release_tx.send(());
                wait_until(
                    "original call commits after stale consent rejection",
                    || async {
                        let st = daemon
                            .human
                            .reflect(&HumanReflectRequest::default())
                            .await
                            .unwrap()
                            .status;
                        st.reflected_today == 1 && st.pending_proposals == 1
                    },
                )
                .await;
                assert!(
                    !saw_cancel.load(Ordering::SeqCst),
                    "stale reflect_consent_set must NOT cancel in-flight call"
                );
                assert_eq!(calls.load(Ordering::SeqCst), 1);
            }
            Case::IneligibleProject => {
                let err = daemon
                    .human
                    .reflect_consent_set(&HumanReflectConsentSetRequest {
                        sources: vec![HumanReflectConsentSetSource {
                            provider: SourceProvider::ClaudeCode,
                            engine_id: eid.clone(),
                        }],
                        project_ids: vec![p_noeg.clone()],
                        include_backlog: true,
                        expected_revision: 1,
                    })
                    .await
                    .unwrap_err();
                assert!(matches!(
                    err,
                    ApiError::Remote { status, .. } if status.as_u16() == 400
                ));
                let _ = release_tx.send(());
                wait_until(
                    "original call commits after ineligible-project rejection",
                    || async {
                        let st = daemon
                            .human
                            .reflect(&HumanReflectRequest::default())
                            .await
                            .unwrap()
                            .status;
                        st.reflected_today == 1 && st.pending_proposals == 1
                    },
                )
                .await;
                assert!(
                    !saw_cancel.load(Ordering::SeqCst),
                    "ineligible-project reflect_consent_set must NOT cancel in-flight call"
                );
                assert_eq!(calls.load(Ordering::SeqCst), 1);
            }
            Case::AcceptedScopeChange => {
                let updated = daemon
                    .human
                    .reflect_consent_set(&HumanReflectConsentSetRequest {
                        sources: vec![HumanReflectConsentSetSource {
                            provider: SourceProvider::ClaudeCode,
                            engine_id: eid.clone(),
                        }],
                        project_ids: vec![p2.clone()],
                        include_backlog: true,
                        expected_revision: 1,
                    })
                    .await
                    .unwrap();
                assert_eq!(updated.revision, 2);
                let _ = release_tx.send(());
                wait_until(
                    "in-flight call observes cancel after accepted scope change",
                    || async { saw_cancel.load(Ordering::SeqCst) },
                )
                .await;
                tokio::time::sleep(Duration::from_millis(200)).await;
                let outputs =
                    sqlite3_scalar_i64(&paths.store_db(), "SELECT COUNT(*) FROM reflect_outputs");
                let seen =
                    sqlite3_scalar_i64(&paths.store_db(), "SELECT COUNT(*) FROM reflect_messages");
                assert_eq!((outputs, seen), (0, 0));
                assert_eq!(calls.load(Ordering::SeqCst), 1);
            }
        }

        daemon.stop().await;
    }
}

/// Fix5 item 3: `reflect_reload` MUST NOT cancel or invalidate an in-flight call when the parsed
/// `ReflectChoice` is unchanged, while changing any field (e.g. `model`) or making `config.toml`
/// invalid MUST cancel the in-flight call and prevent old results from being written.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn r1_reload_unchanged_config_does_not_interrupt_in_flight_while_changes_cancel() {
    #[derive(Clone, Copy)]
    enum Case {
        Unchanged,
        ModelChanged,
        InvalidConfig,
    }

    for case in [Case::Unchanged, Case::ModelChanged, Case::InvalidConfig] {
        let (_tmp, paths) = short_temp_paths("sbr5rld3");
        let now = 1_760_000_000_000;
        let base_cfg = "version = 1\n[reflect]\nclaude_code = \"c\"\n[reflect.engines.c]\nkind = \"claude-code\"\nprogram = \"/opt/fake/claude\"\n";
        write_config(&paths, base_cfg);
        let eid =
            compute_reflect_engine_id(ReflectEngineKind::ClaudeCode, "/opt/fake/claude", "default");
        {
            let mut truth = TruthStore::open_or_init_at(&paths, now).unwrap();
            let (p1, _) = seed_project_and_session(
                &mut truth,
                "/work/r5rld3",
                "claude_code",
                "nat-r5rld3",
                &[(
                    "dk-r5rld3",
                    now - REFLECT_QUIET_MS - 60_000,
                    "Prefer explicit tests on reload.",
                    vec![],
                    vec![],
                )],
                now,
            );
            truth
                .set_reflect_consent(
                    &ReflectConsentSetRequest {
                        sources: vec![ReflectConsentSource {
                            provider: SourceProvider::ClaudeCode,
                            engine_id: eid,
                            engine_kind: ReflectEngineKind::ClaudeCode,
                            destination: "claude".into(),
                            model: "default".into(),
                        }],
                        project_ids: vec![p1],
                        include_backlog: true,
                        expected_revision: Some(0),
                    },
                    now,
                )
                .unwrap();
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let saw_cancel = Arc::new(AtomicBool::new(false));
        let saw_cancel_mock = Arc::clone(&saw_cancel);
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let factory = mock_factory(
            Arc::clone(&calls),
            Arc::new(move |_, _, cancel| {
                if let Some(tx) = entered_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                    let _ = release_rx
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(5));
                    saw_cancel_mock.store(cancel.load(Ordering::SeqCst), Ordering::SeqCst);
                }
                Ok(json!({
                    "items": [{
                        "action": "new",
                        "category": "workflow",
                        "title": "Explicit reload tests",
                        "body": "Prefer explicit tests on reload.",
                        "reason": "test",
                        "from": "U1",
                        "quote": "Prefer explicit tests on reload."
                    }]
                })
                .to_string())
            }),
        );

        let daemon = RunningDaemon::start(
            DaemonConfig::new(paths.clone())
                .with_clock(Arc::new(move || now))
                .with_reflect_engine_factory(factory),
        )
        .await;

        tokio::task::spawn_blocking(move || {
            entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        })
        .await
        .unwrap();

        match case {
            Case::Unchanged => {
                // Touch file with only a comment added -> identical parsed `ReflectChoice`.
                write_config(&paths, &format!("# comment\n{base_cfg}"));
                let _ = daemon.human.reflect_reload().await.unwrap();
                let _ = release_tx.send(());
                wait_until("original call commits after no-op reload", || async {
                    let st = daemon
                        .human
                        .reflect(&HumanReflectRequest::default())
                        .await
                        .unwrap()
                        .status;
                    st.reflected_today == 1 && st.pending_proposals == 1
                })
                .await;
                assert!(
                    !saw_cancel.load(Ordering::SeqCst),
                    "unchanged reflect_reload must NOT cancel in-flight call"
                );
                assert_eq!(calls.load(Ordering::SeqCst), 1);
            }
            Case::ModelChanged => {
                write_config(&paths, &format!("{base_cfg}model = \"sonnet\"\n"));
                let reload_task = tokio::spawn({
                    let human = daemon.human.clone();
                    async move { human.reflect_reload().await.unwrap() }
                });
                // Release mock shortly after reload triggers cancel so reload applies cleanly.
                tokio::time::sleep(Duration::from_millis(80)).await;
                let _ = release_tx.send(());
                let _ = reload_task.await.unwrap();
                assert!(
                    saw_cancel.load(Ordering::SeqCst),
                    "model change on reflect_reload MUST cancel in-flight call"
                );
                let outputs =
                    sqlite3_scalar_i64(&paths.store_db(), "SELECT COUNT(*) FROM reflect_outputs");
                let seen =
                    sqlite3_scalar_i64(&paths.store_db(), "SELECT COUNT(*) FROM reflect_messages");
                assert_eq!((outputs, seen), (0, 0));
                assert_eq!(calls.load(Ordering::SeqCst), 1);
            }
            Case::InvalidConfig => {
                write_config(
                    &paths,
                    "version = 1\n[reflect]\nclaude_code = \"missing\"\n",
                );
                let reload_task = tokio::spawn({
                    let human = daemon.human.clone();
                    async move { human.reflect_reload().await.unwrap() }
                });
                tokio::time::sleep(Duration::from_millis(80)).await;
                let _ = release_tx.send(());
                let st = reload_task.await.unwrap();
                assert!(matches!(st.state, ReflectWorkerState::ConfigInvalid { .. }));
                assert!(
                    saw_cancel.load(Ordering::SeqCst),
                    "invalid config on reflect_reload MUST cancel in-flight call"
                );
                let outputs =
                    sqlite3_scalar_i64(&paths.store_db(), "SELECT COUNT(*) FROM reflect_outputs");
                let seen =
                    sqlite3_scalar_i64(&paths.store_db(), "SELECT COUNT(*) FROM reflect_messages");
                assert_eq!((outputs, seen), (0, 0));
                assert_eq!(calls.load(Ordering::SeqCst), 1);
            }
        }

        daemon.stop().await;
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn r1_reflect_reload_reports_applied_true_and_timeout_false() {
    let (_dir, paths) = short_temp_paths("sbrrld");
    let now_ms = 1_750_000_000_000i64;
    let clock = Arc::new(move || now_ms);

    write_config(
        &paths,
        r#"version = 1
[reflect]
claude_code = "claude"
[reflect.engines.claude]
kind = "claude-code"
program = "/opt/fake/claude"
"#,
    );

    {
        let mut truth = TruthStore::open_or_init_at(&paths, now_ms).unwrap();
        let (pid, _) = seed_project_and_session(
            &mut truth,
            "/work/rld",
            "claude_code",
            "nat-rld-1",
            &[(
                "dk-rld-1",
                now_ms - REFLECT_QUIET_MS - 60_000,
                "Blocking reflection session for reload timeout test.",
                vec![],
                vec![],
            )],
            now_ms,
        );
        let eid =
            compute_reflect_engine_id(ReflectEngineKind::ClaudeCode, "/opt/fake/claude", "default");
        truth
            .set_reflect_consent(
                &ReflectConsentSetRequest {
                    sources: vec![ReflectConsentSource {
                        provider: SourceProvider::ClaudeCode,
                        engine_id: eid,
                        engine_kind: ReflectEngineKind::ClaudeCode,
                        destination: "claude".into(),
                        model: "default".into(),
                    }],
                    project_ids: vec![pid],
                    include_backlog: true,
                    expected_revision: None,
                },
                now_ms,
            )
            .unwrap();
    }

    let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
    let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));
    let release = Arc::new(AtomicBool::new(false));
    let calls = Arc::new(AtomicUsize::new(0));
    let factory = {
        let entered_tx = Arc::clone(&entered_tx);
        let release = Arc::clone(&release);
        mock_factory(
            Arc::clone(&calls),
            Arc::new(move |_, _, _cancel| {
                if let Some(tx) = entered_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                // Intentionally ignore cancel until `release` so the worker stays busy past the
                // 3s `SYNC_WAIT_CAP` during `reflect_reload()`.
                let limit = Instant::now() + Duration::from_secs(10);
                while !release.load(Ordering::SeqCst) && Instant::now() < limit {
                    thread::sleep(Duration::from_millis(15));
                }
                Ok(r#"{"items":[]}"#.to_owned())
            }),
        )
    };

    let daemon = RunningDaemon::start(
        DaemonConfig::new(paths.clone())
            .with_clock(clock)
            .with_reflect_engine_factory(factory),
    )
    .await;

    tokio::task::spawn_blocking(move || {
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("reflect worker did not enter model call");
    })
    .await
    .unwrap();

    // Ordinary status read omits `reload_applied`.
    let live_status = daemon
        .human
        .reflect(&HumanReflectRequest::default())
        .await
        .unwrap()
        .status;
    assert_eq!(live_status.reload_applied, None);

    // Reload while worker is blocked past 3s -> `reload_applied: Some(false)`.
    write_config(&paths, "version = 1\n");
    let timed_out = daemon.human.reflect_reload().await.unwrap();
    assert_eq!(
        timed_out.reload_applied,
        Some(false),
        "reflect_reload must report reload_applied=Some(false) when worker stays busy past wait cap"
    );

    // Release the blocked call -> worker applies Off, and a follow-up reload confirms `Some(true)`.
    release.store(true, Ordering::SeqCst);
    wait_until("reflect worker reached Off after release", || async {
        let st = daemon
            .human
            .reflect(&HumanReflectRequest::default())
            .await
            .unwrap()
            .status;
        st.state == ReflectWorkerState::Off
    })
    .await;
    let applied = daemon.human.reflect_reload().await.unwrap();
    assert_eq!(applied.state, ReflectWorkerState::Off);
    assert_eq!(applied.reload_applied, Some(true));

    daemon.stop().await;
}

#[tokio::test]
async fn r6_same_reload_during_first_call() {
    r6_concurrent_reload_scenario(false).await;
}

#[tokio::test]
async fn r6_reverted_before_apply() {
    r6_concurrent_reload_scenario(true).await;
}

async fn r6_concurrent_reload_scenario(rewind: bool) {
    let (_tmp, paths) = short_temp_paths("sbr6rld");
    let now = 1_760_000_000_000;
    let base_cfg = "version = 1\n[reflect]\nclaude_code = \"c\"\n[reflect.engines.c]\nkind = \"claude-code\"\nprogram = \"/opt/fake/claude\"\n";
    write_config(&paths, if rewind { base_cfg } else { "version = 1\n" });
    let eid =
        compute_reflect_engine_id(ReflectEngineKind::ClaudeCode, "/opt/fake/claude", "default");
    {
        let mut truth = TruthStore::open_or_init_at(&paths, now).unwrap();
        let (p1, _) = seed_project_and_session(
            &mut truth,
            "/work/r6rld",
            "claude_code",
            "nat-r6rld",
            &[(
                "dk-r6rld",
                now - REFLECT_QUIET_MS - 60_000,
                "Prefer explicit tests on reload.",
                vec![],
                vec![],
            )],
            now,
        );
        truth
            .set_reflect_consent(
                &ReflectConsentSetRequest {
                    sources: vec![ReflectConsentSource {
                        provider: SourceProvider::ClaudeCode,
                        engine_id: eid,
                        engine_kind: ReflectEngineKind::ClaudeCode,
                        destination: "claude".into(),
                        model: "default".into(),
                    }],
                    project_ids: vec![p1],
                    include_backlog: true,
                    expected_revision: Some(0),
                },
                now,
            )
            .unwrap();
    }

    let calls = Arc::new(AtomicUsize::new(0));
    let seen = Arc::new(AtomicBool::new(false));
    let mark = Arc::clone(&seen);
    let give_go = Arc::new(AtomicBool::new(false));
    let go = Arc::clone(&give_go);
    let log = Arc::new(Mutex::new(Vec::new()));
    let log2 = Arc::clone(&log);
    let factory = mock_factory(
        Arc::clone(&calls),
        Arc::new(move |_, prompt, cancel| {
            let first = {
                let mut list = log2.lock().unwrap();
                list.push(prompt.to_owned());
                list.len() == 1
            };
            if first {
                let until = Instant::now() + Duration::from_secs(5);
                while Instant::now() < until && !go.load(Ordering::SeqCst) {
                    if cancel.load(Ordering::SeqCst) {
                        mark.store(true, Ordering::SeqCst);
                        if !rewind {
                            break;
                        }
                    }
                    thread::sleep(Duration::from_millis(5));
                }
            }
            Ok(r#"{"items":[]}"#.into())
        }),
    );

    let daemon = RunningDaemon::start(
        DaemonConfig::new(paths.clone())
            .with_clock(Arc::new(move || now))
            .with_reflect_engine_factory(factory),
    )
    .await;

    if rewind {
        wait_until("entered initial A", || async {
            calls.load(Ordering::SeqCst) == 1
        })
        .await;
        write_config(&paths, "version = 1\n");
    } else {
        write_config(&paths, base_cfg);
    }

    let h = HumanClient::new(paths.clone());
    let job = tokio::spawn(async move { h.reflect_reload().await.unwrap() });
    wait_until("changing reload reached worker", || async {
        if rewind {
            seen.load(Ordering::SeqCst)
        } else {
            calls.load(Ordering::SeqCst) == 1
        }
    })
    .await;

    if rewind {
        write_config(&paths, base_cfg);
    }

    let go2 = Arc::clone(&give_go);
    let release = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(600)).await;
        go2.store(true, Ordering::SeqCst);
    });
    let second = daemon.human.reflect_reload().await.unwrap();
    let first = job.await.unwrap();
    release.await.unwrap();

    wait_until("worker committed", || async {
        daemon
            .human
            .reflect(&HumanReflectRequest::default())
            .await
            .unwrap()
            .status
            .reflected_today
            == 1
    })
    .await;
    daemon.stop().await;

    let recorded = log.lock().unwrap();
    assert_eq!(second.reload_applied, Some(true));
    if rewind {
        assert!(
            first.reload_applied != Some(true) || first.state == ReflectWorkerState::Off,
            "first reload requested Off but returned {first:?}"
        );
    } else {
        assert_eq!(first.reload_applied, Some(true));
        assert_eq!(
            recorded.len(),
            1,
            "unchanged reload during first call must not cancel or re-send"
        );
    }
}

#[tokio::test]
async fn r6_loopback_key_rotation() {
    r6_loopback_scenario(false).await;
}

#[tokio::test]
async fn r6_loopback_after_reload_timeout() {
    r6_loopback_scenario(true).await;
}

async fn r6_loopback_scenario(start_off: bool) {
    let (_tmp, paths) = short_temp_paths("sbr6http");
    let now = 1_760_000_000_000;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let cfg = format!(
        "version = 1\n[reflect]\ncodex = \"local\"\n[reflect.engines.local]\nkind = \"openai-compatible\"\nbase_url = \"{url}\"\nmodel = \"demo\"\napi_key = \"file:k1\"\n"
    );
    write_config(&paths, if start_off { "version = 1\n" } else { &cfg });
    siltbed_embed::secrets::write_secret(&paths.secrets_dir(), "k1", "demoFirst").unwrap();
    {
        let mut truth = TruthStore::open_or_init_at(&paths, now).unwrap();
        let mut pids = vec![];
        for i in 0..2 {
            let (pid, _) = seed_project_and_session(
                &mut truth,
                &format!("/work/http-{i}"),
                "codex",
                &format!("nat-http-{i}"),
                &[(
                    &format!("dk-http-{i}"),
                    now - REFLECT_QUIET_MS - 90_000 + i * 1000,
                    &format!("Please always run local regression check number {i}."),
                    vec![],
                    vec![],
                )],
                now,
            );
            pids.push(pid);
        }
        truth
            .set_reflect_consent(
                &ReflectConsentSetRequest {
                    sources: vec![ReflectConsentSource {
                        provider: SourceProvider::Codex,
                        engine_id: compute_reflect_engine_id(
                            ReflectEngineKind::OpenAiCompatible,
                            &url,
                            "demo",
                        ),
                        engine_kind: ReflectEngineKind::OpenAiCompatible,
                        destination: "127.0.0.1".into(),
                        model: "demo".into(),
                    }],
                    project_ids: pids,
                    include_backlog: true,
                    expected_revision: Some(0),
                },
                now,
            )
            .unwrap();
    }

    let logs = Arc::new(Mutex::new(Vec::new()));
    let copy = Arc::clone(&logs);
    let progress = Arc::new(AtomicUsize::new(0));
    let permit = Arc::clone(&progress);
    listener.set_nonblocking(true).unwrap();
    let server = thread::spawn(move || {
        let until = Instant::now() + Duration::from_secs(18);
        let body = json!({"choices":[{"message":{"content":"{\"items\":[]}"}}]}).to_string();
        while Instant::now() < until && permit.load(Ordering::SeqCst) < 9 {
            if let Ok((mut stream, _)) = listener.accept() {
                let req = read_full_http_request(&mut stream).0;
                let idx = {
                    let mut list = copy.lock().unwrap();
                    list.push((
                        req.contains("Bearer demoFirst"),
                        req.contains("Bearer demoNext"),
                        req.contains("regression check number 0"),
                        req.contains("regression check number 1"),
                    ));
                    list.len()
                };
                while Instant::now() < until && permit.load(Ordering::SeqCst) < idx {
                    thread::sleep(Duration::from_millis(5));
                }
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
            } else {
                thread::sleep(Duration::from_millis(5));
            }
        }
    });

    let daemon =
        RunningDaemon::start(DaemonConfig::new(paths.clone()).with_clock(Arc::new(move || now)))
            .await;

    if start_off {
        write_config(&paths, &cfg);
        let first = daemon.human.reflect_reload().await.unwrap();
        assert_eq!(first.reload_applied, Some(true));
    }
    wait_until("first http", || async { !logs.lock().unwrap().is_empty() }).await;

    siltbed_embed::secrets::write_secret(&paths.secrets_dir(), "k1", "demoNext").unwrap();
    if !start_off {
        assert_eq!(
            daemon.human.reflect_reload().await.unwrap().reload_applied,
            Some(true)
        );
    }

    progress.store(1, Ordering::SeqCst);
    wait_until("second http", || async { logs.lock().unwrap().len() >= 2 }).await;

    if start_off {
        let h = HumanClient::new(paths.clone());
        let job = tokio::spawn(async move { h.reflect_reload().await.unwrap() });
        tokio::time::sleep(Duration::from_millis(600)).await;
        progress.store(5, Ordering::SeqCst);
        let st = job.await.unwrap();
        assert_eq!(st.reload_applied, Some(true));
    } else {
        progress.store(5, Ordering::SeqCst);
    }

    wait_until("both committed", || async {
        daemon
            .human
            .reflect(&HumanReflectRequest::default())
            .await
            .unwrap()
            .status
            .reflected_today
            == 2
    })
    .await;

    daemon.stop().await;
    progress.store(9, Ordering::SeqCst);
    server.join().unwrap();

    let recorded = logs.lock().unwrap();
    assert!(recorded[0].0 && recorded[1].1);
    assert_eq!(
        recorded.len(),
        2,
        "same config reload must not cancel or re-send second session"
    );
}

#[derive(Clone, Copy)]
enum PreSpawnStopAction {
    Revoke,
    ReplaceConsent,
    PurgeSession,
    UndoSession,
    HumanOnly,
    Archive,
}

#[tokio::test]
async fn r6_revoke_before_spawn_waits_and_spawns_nothing() {
    r6_before_spawn_stop_scenario(PreSpawnStopAction::Revoke).await;
}

#[tokio::test]
async fn r6_replace_before_spawn_waits_and_spawns_nothing() {
    r6_before_spawn_stop_scenario(PreSpawnStopAction::ReplaceConsent).await;
}

#[tokio::test]
async fn r6_purge_before_spawn_waits_and_spawns_nothing() {
    r6_before_spawn_stop_scenario(PreSpawnStopAction::PurgeSession).await;
}

#[tokio::test]
async fn r6_undo_session_before_spawn_waits_and_spawns_nothing() {
    r6_before_spawn_stop_scenario(PreSpawnStopAction::UndoSession).await;
}

#[tokio::test]
async fn r6_human_only_before_spawn_waits_and_spawns_nothing() {
    r6_before_spawn_stop_scenario(PreSpawnStopAction::HumanOnly).await;
}

#[tokio::test]
async fn r6_archive_before_spawn_waits_and_spawns_nothing() {
    r6_before_spawn_stop_scenario(PreSpawnStopAction::Archive).await;
}

struct BeforeSpawnGateEngine {
    inner: siltbed_reflect::ConfiguredReflectEngine,
    entered: Arc<AtomicBool>,
    call_finished: Arc<AtomicBool>,
}

impl ReflectEngine for BeforeSpawnGateEngine {
    fn complete_with_cancel(
        &self,
        prompt: &str,
        schema: &serde_json::Value,
        deadline: Instant,
        cancel: &Arc<AtomicBool>,
    ) -> Result<String, ReflectError> {
        if prompt.contains(siltbed_reflect::probe::SAMPLE_TURN_TEXT) {
            return self
                .inner
                .complete_with_cancel(prompt, schema, deadline, cancel);
        }
        self.entered.store(true, Ordering::SeqCst);
        let wait_cancel_limit = Instant::now() + Duration::from_secs(3);
        while !cancel.load(Ordering::SeqCst) && Instant::now() < wait_cancel_limit {
            thread::sleep(Duration::from_millis(5));
        }
        // Hold briefly right before invoking the real local-agent runner to prove the RPC
        // waits until this call actually stops sending before returning.
        thread::sleep(Duration::from_millis(250));
        let res = self
            .inner
            .complete_with_cancel(prompt, schema, deadline, cancel);
        self.call_finished.store(true, Ordering::SeqCst);
        res
    }
}

struct RefusingToStopEngine {
    inner: siltbed_reflect::ConfiguredReflectEngine,
    entered: Arc<AtomicBool>,
    release: Arc<AtomicBool>,
}

impl ReflectEngine for RefusingToStopEngine {
    fn complete_with_cancel(
        &self,
        prompt: &str,
        schema: &serde_json::Value,
        deadline: Instant,
        cancel: &Arc<AtomicBool>,
    ) -> Result<String, ReflectError> {
        if prompt.contains(siltbed_reflect::probe::SAMPLE_TURN_TEXT) {
            return self
                .inner
                .complete_with_cancel(prompt, schema, deadline, cancel);
        }
        self.entered.store(true, Ordering::SeqCst);
        let limit = Instant::now() + Duration::from_secs(10);
        while !self.release.load(Ordering::SeqCst) && Instant::now() < limit {
            thread::sleep(Duration::from_millis(10));
        }
        // Delegate to the real runner after release: must observe cancel and spawn nothing.
        self.inner
            .complete_with_cancel(prompt, schema, deadline, cancel)
    }
}

async fn r6_before_spawn_stop_scenario(action: PreSpawnStopAction) {
    let (tmp, paths) = short_temp_paths("sbr6spn");
    let now = 1_760_000_000_000;
    let spawn_log = tmp.path().join("spawned.log");
    let prog = write_fake_script(
        tmp.path(),
        "fake-agent",
        &format!(
            "prompt=$(/bin/cat)\n\
             if printf '%s' \"$prompt\" | /usr/bin/grep -q \"每次提交前都先跑 cargo fmt\"; then\n\
               printf '{{\"structured_output\":{{\"items\":[]}}}}\\n'\n\
               exit 0\n\
             fi\n\
             echo SPAWNED >> \"{}\"\n\
             printf '{{\"structured_output\":{{\"items\":[]}}}}\\n'\n",
            spawn_log.display()
        ),
    );
    write_config(
        &paths,
        &format!(
            "version = 1\n[reflect]\nclaude_code = \"c\"\n[reflect.engines.c]\nkind = \"claude-code\"\nprogram = \"{}\"\n",
            prog.display()
        ),
    );
    let eid = compute_reflect_engine_id(
        ReflectEngineKind::ClaudeCode,
        prog.to_str().unwrap(),
        "default",
    );
    let (sess_id, next_pid, mem_id) = {
        let mut truth = TruthStore::open_or_init_at(&paths, now).unwrap();
        let (p1, s1) = seed_project_and_session(
            &mut truth,
            "/work/r6spn1",
            "claude_code",
            "nat-r6spn1",
            &[(
                "dk-r6spn1",
                now - REFLECT_QUIET_MS - 60_000,
                "Never spawn after cancel.",
                vec![],
                vec![],
            )],
            now,
        );
        let mem_id = match truth
            .remember(
                &siltbed_store::RememberRequest {
                    actor: if matches!(action, PreSpawnStopAction::UndoSession) {
                        siltbed_core::trust::WriteActor::Agent
                    } else {
                        siltbed_core::trust::WriteActor::Human
                    },
                    scope: Scope::Project,
                    project_id: Some(p1.clone()),
                    origin_project_id: Some(p1.clone()),
                    lifecycle: Lifecycle::Durable,
                    topic_key: Some("r6/mem".into()),
                    memory_id: None,
                    expected_version: None,
                    supersedes_memory_id: None,
                    supersede_decision: None,
                    category: Category::Workflow,
                    stance: Stance::Affirmed,
                    title: "Pre-spawn archive target".into(),
                    body: "Existing memory attached to project.".into(),
                    reason: "seed".into(),
                    quote: None,
                    unverified_quote: None,
                    refs: vec![],
                    provider: Some("claude_code".into()),
                    native_session_id: Some("nat-r6spn1".into()),
                    git_branch: None,
                    confidence: 1.0,
                    valid_from: None,
                    valid_to: None,
                    expires_at: None,
                    idempotency_key: None,
                    allow_global_policy_override: false,
                },
                now,
            )
            .unwrap()
        {
            siltbed_store::RememberOutcome::Written { state, .. } => state.memory_id,
            other => panic!("unexpected remember outcome: {other:?}"),
        };
        truth
            .set_reflect_consent(
                &ReflectConsentSetRequest {
                    sources: vec![ReflectConsentSource {
                        provider: SourceProvider::ClaudeCode,
                        engine_id: eid.clone(),
                        engine_kind: ReflectEngineKind::ClaudeCode,
                        destination: "claude".into(),
                        model: "default".into(),
                    }],
                    project_ids: vec![p1],
                    include_backlog: true,
                    expected_revision: Some(0),
                },
                now,
            )
            .unwrap();
        let (p2, _) = seed_project_and_session(
            &mut truth,
            "/work/r6spn2",
            "claude_code",
            "nat-r6spn2",
            &[("dk-r6spn2", now, "Quiet period.", vec![], vec![])],
            now,
        );
        (s1, p2, mem_id)
    };

    let entered = Arc::new(AtomicBool::new(false));
    let call_finished = Arc::new(AtomicBool::new(false));

    let entered_f = Arc::clone(&entered);
    let finished_f = Arc::clone(&call_finished);
    let factory: ReflectEngineFactory = Arc::new(move |cfg, runtime: &ReflectRuntimePaths| {
        Arc::new(BeforeSpawnGateEngine {
            inner: siltbed_reflect::ConfiguredReflectEngine::new(cfg.clone(), runtime.clone()),
            entered: Arc::clone(&entered_f),
            call_finished: Arc::clone(&finished_f),
        })
    });

    let daemon = RunningDaemon::start(
        DaemonConfig::new(paths.clone())
            .with_clock(Arc::new(move || now))
            .with_reflect_engine_factory(factory),
    )
    .await;

    wait_until("real call reached pre-spawn gate", || async {
        entered.load(Ordering::SeqCst)
    })
    .await;

    let started = Instant::now();
    match action {
        PreSpawnStopAction::Revoke => {
            daemon.human.reflect_consent_revoke().await.unwrap();
        }
        PreSpawnStopAction::ReplaceConsent => {
            daemon
                .human
                .reflect_consent_set(&HumanReflectConsentSetRequest {
                    sources: vec![HumanReflectConsentSetSource {
                        provider: SourceProvider::ClaudeCode,
                        engine_id: eid,
                    }],
                    project_ids: vec![next_pid],
                    include_backlog: true,
                    expected_revision: 1,
                })
                .await
                .unwrap();
        }
        PreSpawnStopAction::PurgeSession => {
            let plan = daemon
                .human
                .purge_plan(&HumanPurgePlanRequest {
                    target: PurgeTarget::Session(sess_id.clone()),
                })
                .await
                .unwrap();
            let PurgePlanOutcome::Planned(planned) = plan.outcome else {
                panic!("expected planned purge");
            };
            let resp = daemon
                .human
                .purge(&HumanPurgeRequest {
                    target: PurgeTarget::Session(sess_id),
                    plan_token: planned.plan_token,
                })
                .await
                .unwrap();
            assert!(matches!(
                resp.outcome,
                siltbed_core::api::purge::PurgeOutcome::Purged(_)
            ));
        }
        PreSpawnStopAction::UndoSession => {
            let plan = daemon
                .human
                .undo_session_plan(&siltbed_core::api::undo::HumanUndoSessionPlanRequest {
                    provider: "claude_code".into(),
                    native_session_id: "nat-r6spn1".into(),
                })
                .await
                .unwrap();
            let siltbed_core::api::undo::UndoSessionPlanOutcome::Planned(planned) = plan else {
                panic!("expected planned undo_session");
            };
            let outcome = daemon
                .human
                .undo_session(&siltbed_core::api::undo::HumanUndoSessionRequest {
                    provider: "claude_code".into(),
                    native_session_id: "nat-r6spn1".into(),
                    plan_token: planned.plan_token,
                    reason: Some("r6 stop wait test".into()),
                })
                .await
                .unwrap();
            assert!(matches!(
                outcome,
                siltbed_core::api::undo::UndoSessionOutcome::Undone(_)
            ));
        }
        PreSpawnStopAction::HumanOnly => {
            let pol = daemon
                .human
                .access_set(&HumanAccessSetRequest {
                    agent_mode: Some(AgentAccessMode::HumanOnly),
                    require_terminal: None,
                })
                .await
                .unwrap();
            assert_eq!(pol.agent_mode, AgentAccessMode::HumanOnly);
        }
        PreSpawnStopAction::Archive => {
            let outcome = daemon
                .human
                .archive(&HumanArchiveRequest {
                    memory_id: mem_id,
                    expected_version: None,
                    expected_state: None,
                    reason: "r6 stop wait archive".into(),
                })
                .await
                .unwrap();
            assert!(matches!(
                outcome,
                siltbed_core::api::memory::ArchiveOutcome::Archived { .. }
                    | siltbed_core::api::memory::ArchiveOutcome::ProposedArchive { .. }
            ));
        }
    }
    let elapsed = started.elapsed();

    assert!(
        call_finished.load(Ordering::SeqCst),
        "RPC must wait for the cancelled in-flight call to stop sending before returning (returned in {elapsed:?})"
    );
    assert!(
        elapsed >= Duration::from_millis(200),
        "RPC returned too early ({elapsed:?}) before cancelled call wound down"
    );
    assert!(
        !spawn_log.exists(),
        "must not spawn real local-agent process after cancellation"
    );

    daemon.stop().await;
}

#[tokio::test]
async fn r6_reload_timeout_reports_false_and_sends_nothing_after_release() {
    let (tmp, paths) = short_temp_paths("sbr6tmo");
    let now = 1_760_000_000_000;
    let spawn_log = tmp.path().join("spawned.log");
    let prog = write_fake_script(
        tmp.path(),
        "fake-agent-tmo",
        &format!(
            "prompt=$(/bin/cat)\n\
             if printf '%s' \"$prompt\" | /usr/bin/grep -q \"每次提交前都先跑 cargo fmt\"; then\n\
               printf '{{\"structured_output\":{{\"items\":[]}}}}\\n'\n\
               exit 0\n\
             fi\n\
             echo SPAWNED >> \"{}\"\n\
             printf '{{\"structured_output\":{{\"items\":[]}}}}\\n'\n",
            spawn_log.display()
        ),
    );
    write_config(
        &paths,
        &format!(
            "version = 1\n[reflect]\nclaude_code = \"c\"\n[reflect.engines.c]\nkind = \"claude-code\"\nprogram = \"{}\"\n",
            prog.display()
        ),
    );
    let eid = compute_reflect_engine_id(
        ReflectEngineKind::ClaudeCode,
        prog.to_str().unwrap(),
        "default",
    );
    {
        let mut truth = TruthStore::open_or_init_at(&paths, now).unwrap();
        let (pid, _) = seed_project_and_session(
            &mut truth,
            "/work/r6tmo",
            "claude_code",
            "nat-r6tmo",
            &[(
                "dk-r6tmo",
                now - REFLECT_QUIET_MS - 60_000,
                "Timeout must not leak content after release.",
                vec![],
                vec![],
            )],
            now,
        );
        truth
            .set_reflect_consent(
                &ReflectConsentSetRequest {
                    sources: vec![ReflectConsentSource {
                        provider: SourceProvider::ClaudeCode,
                        engine_id: eid,
                        engine_kind: ReflectEngineKind::ClaudeCode,
                        destination: "claude".into(),
                        model: "default".into(),
                    }],
                    project_ids: vec![pid],
                    include_backlog: true,
                    expected_revision: Some(0),
                },
                now,
            )
            .unwrap();
    }

    let entered = Arc::new(AtomicBool::new(false));
    let release = Arc::new(AtomicBool::new(false));

    let entered_f = Arc::clone(&entered);
    let release_f = Arc::clone(&release);
    let factory: ReflectEngineFactory = Arc::new(move |cfg, runtime: &ReflectRuntimePaths| {
        Arc::new(RefusingToStopEngine {
            inner: siltbed_reflect::ConfiguredReflectEngine::new(cfg.clone(), runtime.clone()),
            entered: Arc::clone(&entered_f),
            release: Arc::clone(&release_f),
        })
    });

    let daemon = RunningDaemon::start(
        DaemonConfig::new(paths.clone())
            .with_clock(Arc::new(move || now))
            .with_reflect_engine_factory(factory),
    )
    .await;

    wait_until("entered refusing engine", || async {
        entered.load(Ordering::SeqCst)
    })
    .await;

    // Switch to Off while engine intentionally refuses to stop past 3s -> reload_applied == Some(false).
    write_config(&paths, "version = 1\n");
    let first = daemon.human.reflect_reload().await.unwrap();
    assert_eq!(first.state, ReflectWorkerState::Off);
    assert_eq!(first.reload_applied, Some(false));

    // A follow-up reload with the SAME Off config must STILL wait for the previously cancelled call!
    let client2 = HumanClient::new(paths.clone());
    let second_job = tokio::spawn(async move { client2.reflect_reload().await.unwrap() });
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert!(
        !second_job.is_finished(),
        "same-config reload must still wait while previously cancelled call has not stopped"
    );

    release.store(true, Ordering::SeqCst);
    let second = second_job.await.unwrap();
    assert_eq!(second.state, ReflectWorkerState::Off);
    assert_eq!(second.reload_applied, Some(true));
    assert_eq!(second.reflected_today, 0);
    assert!(
        !spawn_log.exists(),
        "released call after timeout must not spawn or send anything"
    );

    daemon.stop().await;
}

#[tokio::test]
async fn r6_concurrent_eight_reloads_at_most_one_extra_call() {
    let (_tmp, paths) = short_temp_paths("sbr6c8");
    let now = 1_760_000_000_000;
    let cfg_a = "version = 1\n[reflect]\nclaude_code = \"c1\"\n[reflect.engines.c1]\nkind = \"claude-code\"\nprogram = \"/opt/fake/claude\"\n";
    let cfg_b = "version = 1\n[reflect]\nclaude_code = \"c2\"\n[reflect.engines.c2]\nkind = \"claude-code\"\nprogram = \"/opt/fake/claude\"\n";
    write_config(&paths, cfg_a);
    let eid =
        compute_reflect_engine_id(ReflectEngineKind::ClaudeCode, "/opt/fake/claude", "default");
    {
        let mut truth = TruthStore::open_or_init_at(&paths, now).unwrap();
        let (pid, _) = seed_project_and_session(
            &mut truth,
            "/work/r6c8",
            "claude_code",
            "nat-r6c8",
            &[(
                "dk-r6c8",
                now - REFLECT_QUIET_MS - 60_000,
                "Concurrent reloads should serialize cleanly.",
                vec![],
                vec![],
            )],
            now,
        );
        truth
            .set_reflect_consent(
                &ReflectConsentSetRequest {
                    sources: vec![ReflectConsentSource {
                        provider: SourceProvider::ClaudeCode,
                        engine_id: eid,
                        engine_kind: ReflectEngineKind::ClaudeCode,
                        destination: "claude".into(),
                        model: "default".into(),
                    }],
                    project_ids: vec![pid],
                    include_backlog: true,
                    expected_revision: Some(0),
                },
                now,
            )
            .unwrap();
    }

    let calls = Arc::new(AtomicUsize::new(0));
    let first_entered = Arc::new(AtomicBool::new(false));
    let first_entered_c = Arc::clone(&first_entered);
    let release_second = Arc::new(AtomicBool::new(false));
    let release_second_c = Arc::clone(&release_second);
    let factory = mock_factory(
        Arc::clone(&calls),
        Arc::new(move |engine_name, _prompt, cancel| {
            if engine_name == "c1" {
                first_entered_c.store(true, Ordering::SeqCst);
                let limit = Instant::now() + Duration::from_secs(5);
                while !cancel.load(Ordering::SeqCst) && Instant::now() < limit {
                    thread::sleep(Duration::from_millis(5));
                }
                return Err(ReflectError::Cancelled);
            }
            // Hold the second real call open while remaining concurrent reloads finish so any
            // spurious cancellation by the other 7 reloads would be caught immediately.
            let limit = Instant::now() + Duration::from_secs(5);
            while !release_second_c.load(Ordering::SeqCst) && Instant::now() < limit {
                if cancel.load(Ordering::SeqCst) {
                    return Err(ReflectError::Cancelled);
                }
                thread::sleep(Duration::from_millis(5));
            }
            Ok(r#"{"items":[]}"#.into())
        }),
    );

    let daemon = RunningDaemon::start(
        DaemonConfig::new(paths.clone())
            .with_clock(Arc::new(move || now))
            .with_reflect_engine_factory(factory),
    )
    .await;

    wait_until("entered initial c1 call", || async {
        first_entered.load(Ordering::SeqCst)
    })
    .await;

    write_config(&paths, cfg_b);

    let mut handles = Vec::new();
    for _ in 0..8 {
        let client = HumanClient::new(paths.clone());
        handles.push(tokio::spawn(async move {
            client.reflect_reload().await.unwrap()
        }));
    }
    let mut results = Vec::new();
    for h in handles {
        results.push(h.await.unwrap());
    }
    for st in &results {
        assert_eq!(st.reload_applied, Some(true));
    }

    release_second.store(true, Ordering::SeqCst);
    wait_until("session committed after concurrent reloads", || async {
        daemon
            .human
            .reflect(&HumanReflectRequest::default())
            .await
            .unwrap()
            .status
            .reflected_today
            == 1
    })
    .await;

    daemon.stop().await;

    let total = calls.load(Ordering::SeqCst);
    assert!(
        total <= 2,
        "8 concurrent reloads triggered {total} real calls (expected at most 2: initial + 1 extra)"
    );
}

struct AbandoningSenderEngine {
    target_addr: std::net::SocketAddr,
    entered: Arc<AtomicBool>,
    release: Arc<AtomicBool>,
    sender_finished: Arc<AtomicBool>,
}

impl ReflectEngine for AbandoningSenderEngine {
    fn complete_with_cancel(
        &self,
        _prompt: &str,
        _schema: &serde_json::Value,
        _deadline: Instant,
        _cancel: &Arc<AtomicBool>,
    ) -> Result<String, ReflectError> {
        unreachable!("daemon must call complete_with_control")
    }

    fn complete_with_control(
        &self,
        prompt: &str,
        _schema: &serde_json::Value,
        deadline: Instant,
        control: &siltbed_reflect::ReflectCallControl,
    ) -> Result<String, ReflectError> {
        // Hold `stopped_sending_guard` in a background sender thread; outer call returns Timeout
        // WITHOUT setting `control.cancel` itself, proving `ActiveCancelGuard::drop` sets cancel
        // and keeps the signal in `cancelling_calls` until the background sender exits.
        let guard = control.stopped_sending_guard();
        let cancel = Arc::clone(&control.cancel);
        let entered = Arc::clone(&self.entered);
        let release = Arc::clone(&self.release);
        let finished = Arc::clone(&self.sender_finished);
        let addr = self.target_addr;
        let payload = prompt.to_owned();
        thread::spawn(move || {
            let _stop_guard = guard;
            entered.store(true, Ordering::SeqCst);
            let limit = Instant::now() + Duration::from_secs(6);
            while !release.load(Ordering::SeqCst) && Instant::now() < limit {
                thread::sleep(Duration::from_millis(5));
            }
            if !cancel.load(Ordering::SeqCst)
                && let Ok(mut stream) = TcpStream::connect(addr)
            {
                let _ = write!(
                    stream,
                    "POST /v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {}\r\n\r\n{}",
                    payload.len(),
                    payload
                );
            }
            finished.store(true, Ordering::SeqCst);
        });

        let wait_until_deadline = deadline.min(Instant::now() + Duration::from_millis(250));
        while Instant::now() < wait_until_deadline {
            thread::sleep(Duration::from_millis(5));
        }
        Err(ReflectError::Timeout)
    }
}

#[tokio::test]
async fn r7_outer_timeout_keeps_background_sender_in_flight_for_revoke_and_reload() {
    for revoke in [true, false] {
        let (_tmp, paths) = short_temp_paths("sbr7tmo");
        let now = 1_760_000_000_000;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{addr}/v1");
        let cfg = format!(
            "version = 1\n[reflect]\ncodex = \"local\"\n[reflect.engines.local]\nkind = \"openai-compatible\"\nbase_url = \"{url}\"\nmodel = \"demo\"\n"
        );
        write_config(&paths, &cfg);
        {
            let mut truth = TruthStore::open_or_init_at(&paths, now).unwrap();
            let (pid, _) = seed_project_and_session(
                &mut truth,
                "/work/r7tmo",
                "codex",
                "nat-r7tmo",
                &[(
                    "dk-r7tmo",
                    now - REFLECT_QUIET_MS - 60_000,
                    "Never leak after outer timeout.",
                    vec![],
                    vec![],
                )],
                now,
            );
            truth
                .set_reflect_consent(
                    &ReflectConsentSetRequest {
                        sources: vec![ReflectConsentSource {
                            provider: SourceProvider::Codex,
                            engine_id: compute_reflect_engine_id(
                                ReflectEngineKind::OpenAiCompatible,
                                &url,
                                "demo",
                            ),
                            engine_kind: ReflectEngineKind::OpenAiCompatible,
                            destination: "127.0.0.1".into(),
                            model: "demo".into(),
                        }],
                        project_ids: vec![pid],
                        include_backlog: true,
                        expected_revision: Some(0),
                    },
                    now,
                )
                .unwrap();
        }

        let entered = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        let sender_finished = Arc::new(AtomicBool::new(false));
        let entered_f = Arc::clone(&entered);
        let release_f = Arc::clone(&release);
        let finished_f = Arc::clone(&sender_finished);
        let factory: ReflectEngineFactory = Arc::new(move |_, _| {
            Arc::new(AbandoningSenderEngine {
                target_addr: addr,
                entered: Arc::clone(&entered_f),
                release: Arc::clone(&release_f),
                sender_finished: Arc::clone(&finished_f),
            })
        });

        let daemon = RunningDaemon::start(
            DaemonConfig::new(paths.clone())
                .with_clock(Arc::new(move || now))
                .with_reflect_engine_factory(factory)
                .with_reflect_call_timeout(Duration::from_millis(200)),
        )
        .await;

        wait_until("background sender entered", || async {
            entered.load(Ordering::SeqCst)
        })
        .await;
        wait_until("outer call timed out and recorded pause", || async {
            let st = daemon
                .human
                .reflect(&HumanReflectRequest::default())
                .await
                .unwrap()
                .status;
            st.sources
                .iter()
                .any(|s| s.pause_reason.as_deref() == Some("timeout"))
        })
        .await;
        assert!(!sender_finished.load(Ordering::SeqCst));

        // Start revoke or reload(Off): must wait for the still-running background sender!
        let rpc_client = HumanClient::new(paths.clone());
        let paths_for_cfg = paths.clone();
        let rpc_task = tokio::spawn(async move {
            if revoke {
                let st = rpc_client.reflect_consent_revoke().await.unwrap();
                assert!(st.active.is_none());
            } else {
                write_config(&paths_for_cfg, "version = 1\n");
                let st = rpc_client.reflect_reload().await.unwrap();
                assert_eq!(st.state, ReflectWorkerState::Off);
                assert_eq!(st.reload_applied, Some(true));
            }
        });

        tokio::time::sleep(Duration::from_millis(250)).await;
        assert!(
            !rpc_task.is_finished(),
            "revoke={revoke} must wait while timed-out background sender has not stopped"
        );

        release.store(true, Ordering::SeqCst);
        rpc_task.await.unwrap();
        wait_until("background sender exited", || async {
            sender_finished.load(Ordering::SeqCst)
        })
        .await;
        assert!(
            listener.accept().is_err(),
            "revoke={revoke}: timed-out background sender must never connect after cancel"
        );
        daemon.stop().await;
    }
}

#[tokio::test]
async fn r7_local_stdin_stops_before_revoke_returns() {
    let (tmp, paths) = short_temp_paths("sbr7io");
    let now = 1_760_000_000_000;
    let prog = tmp.path().join("test-agent");
    let dir = tmp.path();
    fs::write(
        &prog,
        format!(
            r#"#!/usr/bin/python3
import array,fcntl,os,sys,termios,time,pathlib
root=pathlib.Path('{}')
if not (root/'sample').exists():
    sys.stdin.buffer.read()
    (root/'sample').touch()
    print('{{"structured_output":{{"items":[]}}}}')
    sys.exit(0)
if os.fork():
    time.sleep(8)
    sys.exit(0)
os.setsid()
os.close(1)
os.close(2)
(root/'ready').touch()
end=time.monotonic()+7
while not (root/'go').exists() and time.monotonic()<end:
    time.sleep(.005)
buf=array.array('i',[0])
fcntl.ioctl(0,termios.FIONREAD,buf,True)
total=0
while True:
    data=os.read(0,8192)
    if not data: break
    total+=len(data)
(root/'info').write_text(str(buf[0])+' '+str(total))
(root/'done').touch()
"#,
            dir.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&prog, fs::Permissions::from_mode(0o700)).unwrap();
    write_config(
        &paths,
        &format!(
            "version = 1\n[reflect]\nclaude_code = \"c\"\n[reflect.engines.c]\nkind = \"claude-code\"\nprogram = \"{}\"\n",
            prog.display()
        ),
    );
    let eid = compute_reflect_engine_id(
        ReflectEngineKind::ClaudeCode,
        prog.to_str().unwrap(),
        "default",
    );
    {
        let mut truth = TruthStore::open_or_init_at(&paths, now).unwrap();
        let examples: Vec<_> = (0..10)
            .map(|i| {
                (
                    format!("dk-long-{i}"),
                    format!("Example {i} {}", "测试输入".repeat(900)),
                )
            })
            .collect();
        let msgs: Vec<_> = examples
            .iter()
            .enumerate()
            .map(|(i, (dk, t))| {
                (
                    dk.as_str(),
                    now - REFLECT_QUIET_MS - 60_000 + i64::try_from(i).unwrap(),
                    t.as_str(),
                    vec![],
                    vec![],
                )
            })
            .collect();
        let (pid, _) = seed_project_and_session(
            &mut truth,
            "/work/r7stdin",
            "claude_code",
            "nat-r7stdin",
            &msgs,
            now,
        );
        truth
            .set_reflect_consent(
                &ReflectConsentSetRequest {
                    sources: vec![ReflectConsentSource {
                        provider: SourceProvider::ClaudeCode,
                        engine_id: eid,
                        engine_kind: ReflectEngineKind::ClaudeCode,
                        destination: "claude".into(),
                        model: "default".into(),
                    }],
                    project_ids: vec![pid],
                    include_backlog: true,
                    expected_revision: Some(0),
                },
                now,
            )
            .unwrap();
    }

    let daemon =
        RunningDaemon::start(DaemonConfig::new(paths.clone()).with_clock(Arc::new(move || now)))
            .await;
    wait_until("detached input reader ready", || async {
        dir.join("ready").exists()
    })
    .await;

    let st = daemon.human.reflect_consent_revoke().await.unwrap();
    assert!(st.active.is_none());

    fs::write(dir.join("go"), "").unwrap();
    wait_until("pipe drained", || async { dir.join("done").exists() }).await;
    let counts: Vec<usize> = fs::read_to_string(dir.join("info"))
        .unwrap()
        .split_whitespace()
        .map(|v| v.parse().unwrap())
        .collect();
    daemon.stop().await;

    assert!(counts[1] > 0);
    assert_eq!(
        counts[0], counts[1],
        "no additional stdin bytes may be written after revoke returns (queued={}, total={})",
        counts[0], counts[1]
    );
}

#[tokio::test]
async fn r7_prepared_write_invalidated_on_reload() {
    let (_tmp, paths) = short_temp_paths("sbr7wr1");
    let now = 1_760_000_000_000;
    let cfg_a = "version = 1\n[reflect]\nclaude_code = \"c1\"\n[reflect.engines.c1]\nkind = \"claude-code\"\nprogram = \"/opt/fake/claude\"\n";
    write_config(&paths, cfg_a);
    let eid =
        compute_reflect_engine_id(ReflectEngineKind::ClaudeCode, "/opt/fake/claude", "default");
    {
        let mut truth = TruthStore::open_or_init_at(&paths, now).unwrap();
        let (pid, _) = seed_project_and_session(
            &mut truth,
            "/work/r7wr1",
            "claude_code",
            "nat-r7wr1",
            &[(
                "dk-r7wr1",
                now - REFLECT_QUIET_MS - 60_000,
                "Prepared writes must be cancelled on reload.",
                vec![],
                vec![],
            )],
            now,
        );
        truth
            .set_reflect_consent(
                &ReflectConsentSetRequest {
                    sources: vec![ReflectConsentSource {
                        provider: SourceProvider::ClaudeCode,
                        engine_id: eid,
                        engine_kind: ReflectEngineKind::ClaudeCode,
                        destination: "claude".into(),
                        model: "default".into(),
                    }],
                    project_ids: vec![pid],
                    include_backlog: true,
                    expected_revision: Some(0),
                },
                now,
            )
            .unwrap();
    }

    thread_local! {
        static R7_CLOCKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }
    let calls = Arc::new(AtomicUsize::new(0));
    let parked = Arc::new(AtomicBool::new(false));
    let entered = Arc::clone(&parked);
    let go = Arc::new(AtomicBool::new(false));
    let release = Arc::clone(&go);
    let factory = mock_factory(
        Arc::clone(&calls),
        Arc::new(move |_, _, _| {
            // Pause on the 2nd clock read after model returns (after verify_runtime_gates,
            // right before queueing the write job on the writer thread).
            R7_CLOCKS.set(2);
            Ok(json!({"items":[{"action":"new","category":"workflow","title":"Prepared write rule","body":"Prepared writes must be cancelled on reload.","reason":"test","from":"U1","quote":"Prepared writes must be cancelled on reload."}]}).to_string())
        }),
    );

    let daemon = RunningDaemon::start(
        DaemonConfig::new(paths.clone())
            .with_clock(Arc::new(move || {
                let left = R7_CLOCKS.get();
                if left > 0 {
                    R7_CLOCKS.set(left - 1);
                    if left == 1 {
                        entered.store(true, Ordering::SeqCst);
                        let until = Instant::now() + Duration::from_secs(5);
                        while !release.load(Ordering::SeqCst) && Instant::now() < until {
                            thread::sleep(Duration::from_millis(5));
                        }
                    }
                }
                now
            }))
            .with_reflect_engine_factory(factory),
    )
    .await;

    wait_until("before queuing write", || async {
        parked.load(Ordering::SeqCst)
    })
    .await;

    write_config(&paths, "version = 1\n");
    let off = daemon.human.reflect_reload().await.unwrap();
    assert_eq!(off.state, ReflectWorkerState::Off);
    assert_eq!(off.reload_applied, Some(true));
    assert_eq!((off.reflected_today, off.pending_proposals), (0, 0));

    go.store(true, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(350)).await;
    let after = daemon
        .human
        .reflect(&HumanReflectRequest::default())
        .await
        .unwrap()
        .status;
    daemon.stop().await;
    assert_eq!(
        (after.reflected_today, after.pending_proposals),
        (0, 0),
        "prepared write must not commit after reload(Off) returned"
    );
}

/// A write that has not begun when the reload arrives is cancelled instead of waited for, so on a
/// busy machine one attempt may miss the mid-write moment. Every attempt checks that the counts the
/// reload reported are final; at least one attempt must catch the reload waiting mid-write.
#[tokio::test]
async fn r7_reload_waits_for_mid_flight_write_and_counts_do_not_change_after() {
    for _ in 0..5 {
        if r7_reload_during_write_attempt().await {
            return;
        }
    }
    panic!("no attempt caught the reload waiting for a mid-flight write");
}

/// Returns whether the reload was seen waiting for the write.
async fn r7_reload_during_write_attempt() -> bool {
    let (_tmp, paths) = short_temp_paths("sbr7wr2");
    let now = 1_760_000_000_000;
    let cfg_a = "version = 1\n[reflect]\nclaude_code = \"c1\"\n[reflect.engines.c1]\nkind = \"claude-code\"\nprogram = \"/opt/fake/claude\"\n";
    write_config(&paths, cfg_a);
    let eid =
        compute_reflect_engine_id(ReflectEngineKind::ClaudeCode, "/opt/fake/claude", "default");
    {
        let mut truth = TruthStore::open_or_init_at(&paths, now).unwrap();
        let (pid, _) = seed_project_and_session(
            &mut truth,
            "/work/r7wr2",
            "claude_code",
            "nat-r7wr2",
            &[(
                "dk-r7wr2",
                now - REFLECT_QUIET_MS - 60_000,
                "Mid-flight write must finish before reload returns.",
                vec![],
                vec![],
            )],
            now,
        );
        truth
            .set_reflect_consent(
                &ReflectConsentSetRequest {
                    sources: vec![ReflectConsentSource {
                        provider: SourceProvider::ClaudeCode,
                        engine_id: eid,
                        engine_kind: ReflectEngineKind::ClaudeCode,
                        destination: "claude".into(),
                        model: "default".into(),
                    }],
                    project_ids: vec![pid],
                    include_backlog: true,
                    expected_revision: Some(0),
                },
                now,
            )
            .unwrap();
    }

    // Hold a SQLite BEGIN IMMEDIATE lock on `store.db` right before the reflect write job executes
    // `write_reflect_proposals` so the writer thread registers `active_write` and then waits mid-write.
    let db_path = paths.store_db();
    let lock_acquired = Arc::new(AtomicBool::new(false));
    let lock_acquired_c = Arc::clone(&lock_acquired);
    let write_submitted = Arc::new(AtomicBool::new(false));
    let write_submitted_c = Arc::clone(&write_submitted);
    let release_lock = Arc::new(AtomicBool::new(false));
    let release_lock_c = Arc::clone(&release_lock);
    let lock_holder = Arc::new(Mutex::new(None::<thread::JoinHandle<()>>));
    let lock_holder_c = Arc::clone(&lock_holder);

    thread_local! {
        static R7_MID_CLOCKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    let calls = Arc::new(AtomicUsize::new(0));
    let factory = mock_factory(
        Arc::clone(&calls),
        Arc::new(move |_, _, _| {
            // Acquire BEGIN IMMEDIATE on store.db before returning from the model call so
            // `write_reflect_proposals` (running after `ActiveWriteGuard::try_begin`) pauses mid-write.
            let db = db_path.clone();
            let acq = Arc::clone(&lock_acquired_c);
            let rel = Arc::clone(&release_lock_c);
            let handle = thread::spawn(move || {
                use std::io::{BufRead, BufReader};
                let mut child = std::process::Command::new("sqlite3")
                    .arg("-bail")
                    .arg(&db)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .expect("spawn sqlite3 lock holder");
                let mut stdin = child.stdin.take().unwrap();
                let mut stdout = BufReader::new(child.stdout.take().unwrap());
                writeln!(stdin, ".timeout 5000\nBEGIN IMMEDIATE;\nSELECT 'LOCKED';").unwrap();
                stdin.flush().unwrap();
                let mut line = String::new();
                let n = stdout.read_line(&mut line).unwrap();
                if n == 0 || line.trim() != "LOCKED" {
                    drop(stdin);
                    let _ = child.wait();
                    let mut err_buf = String::new();
                    let _ = std::io::Read::read_to_string(
                        &mut child.stderr.take().unwrap(),
                        &mut err_buf,
                    );
                    panic!("sqlite3 lock holder failed: line={line:?} stderr={err_buf:?}");
                }
                acq.store(true, Ordering::SeqCst);
                let until = Instant::now() + Duration::from_secs(5);
                while !rel.load(Ordering::SeqCst) && Instant::now() < until {
                    thread::sleep(Duration::from_millis(5));
                }
                let _ = writeln!(stdin, "COMMIT;\n.quit");
                let _ = stdin.flush();
                drop(stdin);
                let _ = child.wait();
            });
            let until = Instant::now() + Duration::from_secs(3);
            while !lock_acquired_c.load(Ordering::SeqCst) && Instant::now() < until {
                thread::sleep(Duration::from_millis(5));
            }
            assert!(lock_acquired_c.load(Ordering::SeqCst));
            *lock_holder_c.lock().unwrap() = Some(handle);
            // Signal `write_submitted` on the 2nd clock read after model returns (right before
            // `shared.writer.run_blocking`), so the test does not race post-model parsing.
            R7_MID_CLOCKS.set(2);
            Ok(json!({"items":[{"action":"new","category":"workflow","title":"Mid-flight write","body":"Mid-flight write must finish before reload returns.","reason":"test","from":"U1","quote":"Mid-flight write must finish before reload returns."}]}).to_string())
        }),
    );

    let daemon = RunningDaemon::start(
        DaemonConfig::new(paths.clone())
            .with_clock(Arc::new(move || {
                let left = R7_MID_CLOCKS.get();
                if left > 0 {
                    R7_MID_CLOCKS.set(left - 1);
                    if left == 1 {
                        write_submitted_c.store(true, Ordering::SeqCst);
                    }
                }
                now
            }))
            .with_reflect_engine_factory(factory),
    )
    .await;

    wait_until("reflect write job submitted under sqlite lock", || async {
        lock_acquired.load(Ordering::SeqCst) && write_submitted.load(Ordering::SeqCst)
    })
    .await;
    // Give the writer thread ~150ms to dequeue the write job, register `active_write`, and park
    // inside SQLite `BEGIN IMMEDIATE`.
    tokio::time::sleep(Duration::from_millis(150)).await;

    write_config(&paths, "version = 1\n");
    let client = HumanClient::new(paths.clone());
    let reload_task = tokio::spawn(async move { client.reflect_reload().await.unwrap() });

    tokio::time::sleep(Duration::from_millis(250)).await;
    let answered_early = reload_task.is_finished();

    release_lock.store(true, Ordering::SeqCst);
    let holder = lock_holder.lock().unwrap().take();
    if let Some(h) = holder {
        tokio::task::spawn_blocking(move || h.join().unwrap())
            .await
            .unwrap();
    }

    let off = reload_task.await.unwrap();
    assert_eq!(off.state, ReflectWorkerState::Off);
    assert_eq!(off.reload_applied, Some(true));
    let written = match (off.reflected_today, off.pending_proposals) {
        (1, 1) => true,
        (0, 0) => false,
        other => panic!("reload reported a half-finished write: {other:?}"),
    };
    assert!(
        !(written && answered_early),
        "the write cannot finish while the lock is held"
    );

    tokio::time::sleep(Duration::from_millis(250)).await;
    let after = daemon
        .human
        .reflect(&HumanReflectRequest::default())
        .await
        .unwrap()
        .status;
    assert_eq!(
        (after.reflected_today, after.pending_proposals),
        (off.reflected_today, off.pending_proposals),
        "counts must not change after reload returned"
    );

    daemon.stop().await;
    written
}
