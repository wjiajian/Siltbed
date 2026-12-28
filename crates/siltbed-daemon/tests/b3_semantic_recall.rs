#![cfg(unix)]
#![allow(clippy::too_many_lines)]

//! Integration tests for semantic search merge in `memoryd` (`docs/MODULES_AND_ACCESS.md` §4.6):
//! shared embedder, three unified recall routes, timeout + single-in-flight query cap, query error
//! backoff isolated from backfill, 60s vs 10m idle unload, pagination cursors, and deterministic
//! concurrency interleaving with backfill, model switch, hard delete, and shutdown.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use siltbed_api::agent::AgentClient;
use siltbed_core::api::agent::{AgentContext, AgentRecallRequest, AgentRememberRequest};
use siltbed_core::api::human::{
    EmbeddingQueryState, EmbeddingState, EmbeddingStatus, HumanApproveRequest,
    HumanPurgePlanRequest, HumanPurgeRequest, HumanReviewRequest,
};
use siltbed_core::api::maintenance::CleanupStepStatus;
use siltbed_core::api::memory::{ApproveOutcome, RememberOutcome};
use siltbed_core::api::purge::{PurgeOutcome, PurgePlanOutcome, PurgeTarget};
use siltbed_core::api::rpc::{BootstrapProjectSelector, ReadProjectSelector};
use siltbed_core::api::search::{RecallHitItem, RecallOutcome, RecallRequest, RecallResult};
use siltbed_core::embedding::{EmbedKind, EmbedSpec};
use siltbed_core::ids::MemoryId;
use siltbed_core::model::{Category, Lifecycle, MatchQuality, Scope, Stance};
use siltbed_core::paths::SiltbedPaths;
use siltbed_core::recall::{RecallInvalidReason, RecallLayer, RecallProjectFilter};
use siltbed_daemon::{BoundDaemon, DaemonConfig, EmbedderFactory};
use siltbed_embed::catalog::BuiltinModel;
use siltbed_embed::{EmbedError, Embedder};
use siltbed_human_api::HumanClient;
use tokio::sync::oneshot;

const MODEL_E5: &str = "multilingual-e5-small";
const MODEL_QWEN: &str = "qwen3-embedding-0.6b";
const TEST_CWD: &str = "/work/siltbed-semantic-test";

#[derive(Clone)]
enum EmbedMode {
    Ok,
    RuntimeError(&'static str),
    Panic,
}

struct Barrier {
    kind: EmbedKind,
    trigger: String,
    entered: Mutex<Option<oneshot::Sender<()>>>,
    release: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
}

struct SemanticFakeController {
    factory_calls: AtomicUsize,
    query_embed_calls: AtomicUsize,
    doc_embed_calls: AtomicUsize,
    in_flight_queries: AtomicUsize,
    max_in_flight_queries: AtomicUsize,
    unload_calls: AtomicUsize,
    instance_unloads: Mutex<Vec<Arc<AtomicUsize>>>,
    doc_mode: Mutex<EmbedMode>,
    query_mode: Mutex<EmbedMode>,
    barrier: Mutex<Option<Arc<Barrier>>>,
}

impl SemanticFakeController {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            factory_calls: AtomicUsize::new(0),
            query_embed_calls: AtomicUsize::new(0),
            doc_embed_calls: AtomicUsize::new(0),
            in_flight_queries: AtomicUsize::new(0),
            max_in_flight_queries: AtomicUsize::new(0),
            unload_calls: AtomicUsize::new(0),
            instance_unloads: Mutex::new(Vec::new()),
            doc_mode: Mutex::new(EmbedMode::Ok),
            query_mode: Mutex::new(EmbedMode::Ok),
            barrier: Mutex::new(None),
        })
    }

    fn set_query_mode(&self, mode: EmbedMode) {
        *self.query_mode.lock().unwrap() = mode;
    }

    fn set_doc_mode(&self, mode: EmbedMode) {
        *self.doc_mode.lock().unwrap() = mode;
    }

    fn instance_unload_count(&self, index: usize) -> usize {
        self.instance_unloads
            .lock()
            .unwrap()
            .get(index)
            .map_or(0, |c| c.load(Ordering::SeqCst))
    }

    fn arm_barrier(
        &self,
        kind: EmbedKind,
        trigger: impl Into<String>,
    ) -> (oneshot::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *self.barrier.lock().unwrap() = Some(Arc::new(Barrier {
            kind,
            trigger: trigger.into(),
            entered: Mutex::new(Some(entered_tx)),
            release: Mutex::new(Some(release_rx)),
        }));
        (entered_rx, release_tx)
    }

    fn factory(self: &Arc<Self>) -> EmbedderFactory {
        let ctrl = Arc::clone(self);
        Arc::new(move |_models_dir: &Path, model: &'static BuiltinModel| {
            ctrl.factory_calls.fetch_add(1, Ordering::SeqCst);
            let instance_unloads = Arc::new(AtomicUsize::new(0));
            ctrl.instance_unloads
                .lock()
                .unwrap()
                .push(Arc::clone(&instance_unloads));
            Arc::new(SemanticFakeEmbedder {
                spec: model.spec(),
                ctrl: Arc::clone(&ctrl),
                state_lock: Mutex::new(()),
                instance_unloads,
            })
        })
    }
}

struct SemanticFakeEmbedder {
    spec: EmbedSpec,
    ctrl: Arc<SemanticFakeController>,
    /// Mirrors `LocalEmbedder::state` so panics poison this instance and `unload()` contends on it.
    state_lock: Mutex<()>,
    instance_unloads: Arc<AtomicUsize>,
}

/// Produce orthogonal axis unit vectors so tests never depend on provisional catalog thresholds:
/// texts containing `TAG_ALPHA` (or query `wal`) get axis 0 (cosine 1.0 with each other),
/// texts containing `TAG_BETA` get axis 1, everything else gets axis 2 (cosine 0.0).
fn semantic_axis_vector(text: &str, dims: usize) -> Vec<f32> {
    let mut v = vec![0.0_f32; dims];
    let lower = text.to_ascii_lowercase();
    if lower.contains("tag_alpha") || lower.contains("wal") {
        v[0] = 1.0;
    } else if lower.contains("tag_beta") {
        v[1] = 1.0;
    } else {
        v[2] = 1.0;
    }
    v
}

struct InFlightGuard<'a>(&'a AtomicUsize);
impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Embedder for SemanticFakeEmbedder {
    fn spec(&self) -> &EmbedSpec {
        &self.spec
    }

    fn split<'a>(&self, text: &'a str) -> Result<Vec<&'a str>, EmbedError> {
        if text.trim().is_empty() {
            return Ok(Vec::new());
        }
        let _guard = self.state_lock.lock().map_err(|_| EmbedError::Runtime {
            reason: "state_lock_poisoned",
        })?;
        Ok(vec![text])
    }

    fn embed(
        &self,
        kind: EmbedKind,
        texts: &[&str],
        _deadline: Instant,
    ) -> Result<Vec<Vec<f32>>, EmbedError> {
        let _query_guard = if kind == EmbedKind::Query {
            let now = self.ctrl.in_flight_queries.fetch_add(1, Ordering::SeqCst) + 1;
            self.ctrl
                .max_in_flight_queries
                .fetch_max(now, Ordering::SeqCst);
            self.ctrl.query_embed_calls.fetch_add(1, Ordering::SeqCst);
            Some(InFlightGuard(&self.ctrl.in_flight_queries))
        } else {
            self.ctrl.doc_embed_calls.fetch_add(1, Ordering::SeqCst);
            None
        };

        let _state_guard = self.state_lock.lock().map_err(|_| EmbedError::Runtime {
            reason: "state_lock_poisoned",
        })?;

        let barrier = {
            let mut slot = self.ctrl.barrier.lock().unwrap();
            if slot
                .as_ref()
                .is_some_and(|b| b.kind == kind && texts.iter().any(|t| t.contains(&b.trigger)))
            {
                slot.take()
            } else {
                None
            }
        };
        if let Some(b) = barrier {
            if let Some(tx) = b.entered.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = b.release.lock().unwrap().take() {
                let _ = rx.recv_timeout(Duration::from_secs(10));
            }
        }

        let mode = match kind {
            EmbedKind::Query => self.ctrl.query_mode.lock().unwrap().clone(),
            EmbedKind::Document => self.ctrl.doc_mode.lock().unwrap().clone(),
        };
        match mode {
            EmbedMode::Ok => Ok(texts
                .iter()
                .map(|t| semantic_axis_vector(t, self.spec.dimensions))
                .collect()),
            EmbedMode::RuntimeError(reason) => Err(EmbedError::Runtime { reason }),
            EmbedMode::Panic => panic!("synthetic query embed panic"),
        }
    }

    fn unload(&self) {
        if let Ok(_guard) = self.state_lock.lock() {
            self.instance_unloads.fetch_add(1, Ordering::SeqCst);
            self.ctrl.unload_calls.fetch_add(1, Ordering::SeqCst);
        }
    }
}

struct RunningDaemon {
    shutdown_tx: Option<oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<()>,
}

impl RunningDaemon {
    fn start(config: DaemonConfig) -> Self {
        let bound = BoundDaemon::bind_with_config(config).expect("bind daemon");
        let (tx, rx) = oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            bound
                .serve_until(async move {
                    let _ = rx.await;
                })
                .await
                .expect("daemon serve_until");
        });
        Self {
            shutdown_tx: Some(tx),
            task,
        }
    }

    async fn stop(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        self.task.await.expect("join daemon task");
    }
}

fn short_temp_paths() -> (tempfile::TempDir, SiltbedPaths) {
    let dir = tempfile::Builder::new()
        .prefix("sbs")
        .tempdir_in("/tmp")
        .expect("create short /tmp dir");
    let paths = SiltbedPaths::from_root(dir.path().join("s"));
    (dir, paths)
}

fn write_builtin_config(paths: &SiltbedPaths, model: &str) {
    fs::create_dir_all(paths.root()).unwrap();
    let content = format!(
        "version = 1\n\n[retrieval]\nembedding = \"local\"\n\n[embedding.local]\nkind = \"builtin\"\nmodel = \"{model}\"\n"
    );
    fs::write(paths.config_file(), content).unwrap();
}

fn write_off_config(paths: &SiltbedPaths) {
    fs::create_dir_all(paths.root()).unwrap();
    fs::write(paths.config_file(), "version = 1\n\n[retrieval]\n").unwrap();
}

fn base_config(
    paths: &SiltbedPaths,
    ctrl: &Arc<SemanticFakeController>,
    clock: Arc<AtomicI64>,
) -> DaemonConfig {
    DaemonConfig::new(paths.clone())
        .with_clock(Arc::new(move || clock.load(Ordering::SeqCst)))
        .with_embedder_factory(ctrl.factory())
        .with_vector_min_pending(1)
        .with_vector_max_wait(Duration::from_millis(30))
        .with_vector_idle_unload(Duration::from_secs(60))
        .with_vector_query_idle_unload(Duration::from_mins(10))
        .with_vector_query_timeout(Duration::from_millis(1_500))
        .with_vector_query_retry_bounds(Duration::from_millis(150), Duration::from_secs(1))
        .with_vector_retry_bounds(Duration::from_secs(60), Duration::from_secs(3600))
}

async fn wait_index_ready(human: &HumanClient) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Ok(st) = human.status().await
            && st.index_ready
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    panic!("index did not become ready");
}

async fn wait_embedding(
    human: &HumanClient,
    pred: impl Fn(&EmbeddingStatus) -> bool,
) -> EmbeddingStatus {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let st = human.embedding().await.expect("query embedding status");
        if pred(&st) {
            return st;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for embedding status; last={st:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn agent_ctx() -> AgentContext {
    AgentContext {
        provider: "claude_code".into(),
        native_session_id: Some("sess-sem-1".into()),
        t3_thread_id: None,
        cwd: Some(TEST_CWD.into()),
        git_remote: None,
        git_common_dir: None,
        git_branch: Some("main".into()),
    }
}

async fn remember_and_approve(
    agent: &AgentClient,
    human: &HumanClient,
    topic_key: &str,
    title: &str,
    body: &str,
) -> MemoryId {
    let outcome = agent
        .remember(&AgentRememberRequest {
            context: agent_ctx(),
            scope: Scope::Project,
            project: BootstrapProjectSelector::Current,
            lifecycle: Lifecycle::Durable,
            topic_key: Some(topic_key.into()),
            memory_id: None,
            expected_version: None,
            supersedes_memory_id: None,
            category: Category::Decision,
            stance: Stance::Affirmed,
            title: title.into(),
            body: body.into(),
            reason: "semantic test".into(),
            quote: None,
            refs: Vec::new(),
            confidence: 1.0,
            valid_from: None,
            valid_to: None,
            expires_at: None,
            idempotency_key: None,
        })
        .await
        .expect("remember");
    let RememberOutcome::Written { state, .. } = outcome else {
        panic!("expected Written, got {outcome:?}");
    };
    let review = human
        .review(&HumanReviewRequest {
            memory_id: Some(state.memory_id.clone()),
            ..HumanReviewRequest::default()
        })
        .await
        .expect("review");
    let item = review
        .items
        .into_iter()
        .find(|i| i.memory_id == state.memory_id)
        .expect("pending review item");
    let approved = human
        .approve(&HumanApproveRequest {
            memory_id: state.memory_id.clone(),
            version_id: item.head_version_id,
            content_hash: item.head_content_hash,
            supersede_decision: None,
            reason: Some("approved".into()),
            expected_state: None,
        })
        .await
        .expect("approve");
    assert!(matches!(approved, ApproveOutcome::Approved { .. }));
    state.memory_id
}

fn unwrap_ok(outcome: RecallOutcome) -> RecallResult {
    match outcome {
        RecallOutcome::Ok(r) => r,
        other @ RecallOutcome::InvalidRequest(_) => {
            panic!("expected RecallOutcome::Ok, got {other:?}")
        }
    }
}

fn memory_ids(res: &RecallResult) -> Vec<MemoryId> {
    res.hits
        .iter()
        .filter_map(|h| match &h.item {
            RecallHitItem::Memory(m) => Some(m.memory_id.clone()),
            RecallHitItem::Event(_) => None,
        })
        .collect()
}

fn scan_vectors_dir_for_needle(vectors_dir: &Path, needle: &[u8]) -> Vec<PathBuf> {
    if !vectors_dir.exists() {
        return Vec::new();
    }
    let mut hits = Vec::new();
    for entry in fs::read_dir(vectors_dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_file() {
            let bytes = fs::read(&path).unwrap();
            if !needle.is_empty() && bytes.windows(needle.len()).any(|w| w == needle) {
                hits.push(path);
            }
        }
    }
    hits
}

#[tokio::test]
async fn unconfigured_recall_is_byte_for_byte_identical_across_all_three_routes() {
    let (_tmp, paths) = short_temp_paths();
    let ctrl = SemanticFakeController::new();
    let clock = Arc::new(AtomicI64::new(10_000));
    let daemon = RunningDaemon::start(base_config(&paths, &ctrl, clock));

    let agent = AgentClient::new(paths.clone());
    let human = HumanClient::new(paths.clone());
    wait_index_ready(&human).await;

    let _ = remember_and_approve(
        &agent,
        &human,
        "sem/base",
        "WAL mode baseline",
        "SQLite WAL durability note.",
    )
    .await;

    let agent_req = AgentRecallRequest {
        context: agent_ctx(),
        queries: vec!["WAL".into()],
        layer: RecallLayer::All,
        project: ReadProjectSelector::All,
        after: None,
        before: None,
        as_of: None,
        include_current_session: true,
        limit: 10,
        cursor: None,
        caller: None,
    };
    let human_req = RecallRequest {
        queries: vec!["WAL".into()],
        layer: RecallLayer::All,
        projects: RecallProjectFilter::All,
        limit: 10,
        ..RecallRequest::default()
    };

    let r1 = agent.recall(&agent_req).await.unwrap();
    let r2 = human.agent_recall(&agent_req).await.unwrap();
    let r3 = human.recall(&human_req).await.unwrap();
    let b1 = serde_json::to_vec(&r1).unwrap();
    let b2 = serde_json::to_vec(&r2).unwrap();
    let b3 = serde_json::to_vec(&r3).unwrap();
    assert_eq!(b1, b2);
    assert_eq!(b1, b3);
    let val: serde_json::Value = serde_json::from_slice(&b1).unwrap();
    assert!(val["detail"].get("semantic").is_none());
    assert_eq!(ctrl.factory_calls.load(Ordering::SeqCst), 0);
    assert_eq!(ctrl.query_embed_calls.load(Ordering::SeqCst), 0);

    daemon.stop().await;
}

#[tokio::test]
async fn all_three_recall_routes_share_one_embedder_merge_vectors_and_skip_queryless() {
    let (_tmp, paths) = short_temp_paths();
    write_builtin_config(&paths, MODEL_E5);

    let ctrl = SemanticFakeController::new();
    let clock = Arc::new(AtomicI64::new(20_000));
    let daemon = RunningDaemon::start(base_config(&paths, &ctrl, clock));

    let agent = AgentClient::new(paths.clone());
    let human = HumanClient::new(paths.clone());
    wait_index_ready(&human).await;

    let m_kw = remember_and_approve(
        &agent,
        &human,
        "sem/kw",
        "WAL checkpoint",
        "Configure WAL checkpoint interval.",
    )
    .await;
    let m_sem = remember_and_approve(
        &agent,
        &human,
        "sem/vec",
        "Journal compaction",
        "Keep write-ahead segments compact TAG_ALPHA.",
    )
    .await;
    let _m_other = remember_and_approve(
        &agent,
        &human,
        "sem/other",
        "Oven recipe",
        "Bake sourdough at 220C.",
    )
    .await;

    wait_embedding(&human, |st| {
        st.state == EmbeddingState::Idle
            && st.entities_stored == 3
            && st.query_state == Some(EmbeddingQueryState::Ready)
    })
    .await;

    let agent_req = AgentRecallRequest {
        context: agent_ctx(),
        queries: vec!["wal".into()],
        layer: RecallLayer::All,
        project: ReadProjectSelector::All,
        after: None,
        before: None,
        as_of: None,
        include_current_session: true,
        limit: 10,
        cursor: None,
        caller: None,
    };
    let human_req = RecallRequest {
        queries: vec!["wal".into()],
        layer: RecallLayer::All,
        projects: RecallProjectFilter::All,
        limit: 10,
        ..RecallRequest::default()
    };

    for res in [
        unwrap_ok(agent.recall(&agent_req).await.unwrap()),
        unwrap_ok(human.agent_recall(&agent_req).await.unwrap()),
        unwrap_ok(human.recall(&human_req).await.unwrap()),
    ] {
        assert_eq!(res.semantic, Some(true));
        let ids = memory_ids(&res);
        assert_eq!(
            ids.len(),
            2,
            "expected keyword + semantic hit only: {ids:?}"
        );
        assert!(ids.contains(&m_kw));
        assert!(ids.contains(&m_sem));
    }

    // Backfill and all three query routes shared the exact same single embedder instance.
    assert_eq!(ctrl.factory_calls.load(Ordering::SeqCst), 1);

    // Queryless enumeration must NOT call query embedder and returns `semantic: None`.
    let q_before = ctrl.query_embed_calls.load(Ordering::SeqCst);
    let enum_res = unwrap_ok(
        human
            .recall(&RecallRequest {
                queries: vec![],
                limit: 10,
                ..RecallRequest::default()
            })
            .await
            .unwrap(),
    );
    assert_eq!(ctrl.query_embed_calls.load(Ordering::SeqCst), q_before);
    assert_eq!(enum_res.semantic, None);
    assert_eq!(enum_res.match_quality, None);

    // Keyword-empty query still returns `semantic: Some(true)` once query vectors succeed.
    let empty_res = unwrap_ok(
        human
            .recall(&RecallRequest {
                queries: vec!["absent_xylophone_term".into()],
                limit: 10,
                ..RecallRequest::default()
            })
            .await
            .unwrap(),
    );
    assert_eq!(empty_res.hits.len(), 0);
    assert_eq!(empty_res.match_quality, Some(MatchQuality::None));
    assert_eq!(empty_res.semantic, Some(true));

    daemon.stop().await;
}

#[tokio::test]
async fn query_timeout_caps_concurrency_at_one_and_recovers_after_background_load() {
    let (_tmp, paths) = short_temp_paths();
    write_builtin_config(&paths, MODEL_E5);

    let ctrl = SemanticFakeController::new();
    let clock = Arc::new(AtomicI64::new(30_000));
    let cfg =
        base_config(&paths, &ctrl, clock).with_vector_query_timeout(Duration::from_millis(120));
    let daemon = RunningDaemon::start(cfg);

    let agent = AgentClient::new(paths.clone());
    let human = HumanClient::new(paths.clone());
    wait_index_ready(&human).await;

    let m_kw =
        remember_and_approve(&agent, &human, "sem/t1", "WAL timeout", "WAL test note.").await;
    let _m_sem = remember_and_approve(
        &agent,
        &human,
        "sem/t2",
        "Semantic note",
        "Related TAG_ALPHA text.",
    )
    .await;
    wait_embedding(&human, |st| {
        st.state == EmbeddingState::Idle && st.entities_stored == 2
    })
    .await;

    // Block Query 1 inside `embed(Query)` so it hits the 120 ms timeout while still holding the permit.
    let (entered_rx, release_tx) = ctrl.arm_barrier(EmbedKind::Query, "wal");

    let req = RecallRequest {
        queries: vec!["wal".into()],
        limit: 10,
        ..RecallRequest::default()
    };
    let t1 = Instant::now();
    let res1 = unwrap_ok(human.recall(&req).await.unwrap());
    assert_eq!(res1.semantic, Some(false));
    assert_eq!(memory_ids(&res1), vec![m_kw.clone()]);
    assert!(t1.elapsed() < Duration::from_secs(1));

    // Confirm Query 1's blocking task really entered `embed(Query)`.
    tokio::time::timeout(Duration::from_secs(2), entered_rx)
        .await
        .expect("query 1 entered barrier")
        .expect("barrier channel");

    // Query 2 arrives while Query 1 is still stuck -> must NOT start a second concurrent embed!
    let res2 = unwrap_ok(human.recall(&req).await.unwrap());
    assert_eq!(res2.semantic, Some(false));
    assert_eq!(ctrl.max_in_flight_queries.load(Ordering::SeqCst), 1);
    assert_eq!(ctrl.query_embed_calls.load(Ordering::SeqCst), 1);

    // Release Query 1 so background load finishes; timeout must NOT pause query health.
    release_tx.send(()).unwrap();
    let wait_done = Instant::now() + Duration::from_secs(2);
    while ctrl.in_flight_queries.load(Ordering::SeqCst) > 0 && Instant::now() < wait_done {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        human.embedding().await.unwrap().query_state,
        Some(EmbeddingQueryState::Ready)
    );

    // Query 3 now succeeds with semantic merge!
    let res3 = unwrap_ok(human.recall(&req).await.unwrap());
    assert_eq!(res3.semantic, Some(true));
    assert_eq!(res3.hits.len(), 2);

    daemon.stop().await;
}

#[tokio::test]
async fn query_errors_and_panic_pause_only_query_path_back_off_and_recover_on_reload() {
    let (_tmp, paths) = short_temp_paths();
    write_builtin_config(&paths, MODEL_E5);

    let ctrl = SemanticFakeController::new();
    let clock = Arc::new(AtomicI64::new(40_000));
    let cfg = base_config(&paths, &ctrl, clock)
        .with_vector_query_retry_bounds(Duration::from_millis(180), Duration::from_secs(2));
    let daemon = RunningDaemon::start(cfg);

    let agent = AgentClient::new(paths.clone());
    let human = HumanClient::new(paths.clone());
    wait_index_ready(&human).await;

    let _ = remember_and_approve(&agent, &human, "sem/e1", "WAL err", "WAL error isolation.").await;
    wait_embedding(&human, |st| {
        st.state == EmbeddingState::Idle && st.entities_stored == 1
    })
    .await;

    // Inject query-only runtime failure while document backfill remains healthy.
    ctrl.set_query_mode(EmbedMode::RuntimeError("gpu_lost"));
    let req = RecallRequest {
        queries: vec!["wal".into()],
        limit: 10,
        ..RecallRequest::default()
    };
    let r1 = unwrap_ok(human.recall(&req).await.unwrap());
    assert_eq!(r1.semantic, Some(false));
    assert_eq!(ctrl.query_embed_calls.load(Ordering::SeqCst), 1);

    let st = human.embedding().await.unwrap();
    assert!(
        !matches!(st.state, EmbeddingState::Paused { .. }),
        "query error must not pause backfill: {st:?}"
    );
    assert!(matches!(
        st.query_state,
        Some(EmbeddingQueryState::Paused {
            ref reason,
            retry_at_ms: Some(_),
        }) if reason == "runtime_error"
    ));

    // Immediate retry while paused must skip `embed(Query)` completely.
    let r2 = unwrap_ok(human.recall(&req).await.unwrap());
    assert_eq!(r2.semantic, Some(false));
    assert_eq!(ctrl.query_embed_calls.load(Ordering::SeqCst), 1);

    // Backfill is NOT paused by query errors: a new memory is embedded cleanly.
    let _ = remember_and_approve(
        &agent,
        &human,
        "sem/e2",
        "Backfill stays alive",
        "TAG_ALPHA still gets backfilled.",
    )
    .await;
    wait_embedding(&human, |st| {
        st.state == EmbeddingState::Idle && st.entities_stored == 2
    })
    .await;

    // Wait for initial backoff (180 ms) to expire -> next query tries again (and doubles backoff).
    tokio::time::sleep(Duration::from_millis(210)).await;
    let r3 = unwrap_ok(human.recall(&req).await.unwrap());
    assert_eq!(r3.semantic, Some(false));
    assert_eq!(ctrl.query_embed_calls.load(Ordering::SeqCst), 2);

    // Trigger query panic after reload clears pause -> caught cleanly without crashing daemon.
    let factories_before_panic = ctrl.factory_calls.load(Ordering::SeqCst);
    ctrl.set_query_mode(EmbedMode::Panic);
    let _ = human.embedding_reload().await.unwrap();
    let r4 = unwrap_ok(human.recall(&req).await.unwrap());
    assert_eq!(r4.semantic, Some(false));
    assert!(matches!(
        human.embedding().await.unwrap().query_state,
        Some(EmbeddingQueryState::Paused { ref reason, .. }) if reason == "embedder_panicked"
    ));

    // Recover and reload -> embedder is rebuilt and semantic search succeeds again.
    ctrl.set_query_mode(EmbedMode::Ok);
    let _ = human.embedding_reload().await.unwrap();
    assert!(ctrl.factory_calls.load(Ordering::SeqCst) > factories_before_panic);
    let r5 = unwrap_ok(human.recall(&req).await.unwrap());
    assert_eq!(r5.semantic, Some(true));
    assert_eq!(r5.hits.len(), 2);
    assert_eq!(
        human.embedding().await.unwrap().query_state,
        Some(EmbeddingQueryState::Ready)
    );

    daemon.stop().await;
}

#[tokio::test]
async fn idle_unload_waits_longer_after_query_than_after_backfill_only() {
    let (_tmp, paths) = short_temp_paths();
    write_builtin_config(&paths, MODEL_E5);

    let ctrl = SemanticFakeController::new();
    let clock = Arc::new(AtomicI64::new(50_000));
    let cfg = base_config(&paths, &ctrl, clock)
        .with_vector_idle_unload(Duration::from_millis(80))
        .with_vector_query_idle_unload(Duration::from_secs(3));
    let daemon = RunningDaemon::start(cfg);

    let agent = AgentClient::new(paths.clone());
    let human = HumanClient::new(paths.clone());
    wait_index_ready(&human).await;

    let _ = remember_and_approve(&agent, &human, "sem/idle", "WAL idle", "WAL idle note.").await;
    wait_embedding(&human, |st| {
        st.state == EmbeddingState::Idle && st.entities_stored == 1
    })
    .await;

    // Backfill-only unloads after ~80 ms.
    let deadline = Instant::now() + Duration::from_secs(2);
    while ctrl.unload_calls.load(Ordering::SeqCst) < 1 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    // The approval may have caused one more batch, and so one more unload.
    tokio::time::sleep(Duration::from_millis(400)).await;
    let unloads = ctrl.unload_calls.load(Ordering::SeqCst);
    assert!(unloads >= 1);

    // Query loads the model -> must NOT unload after 160 ms (> 80 ms), MUST unload after 3 s.
    let res = unwrap_ok(
        human
            .recall(&RecallRequest {
                queries: vec!["wal".into()],
                limit: 10,
                ..RecallRequest::default()
            })
            .await
            .unwrap(),
    );
    assert_eq!(res.semantic, Some(true));

    tokio::time::sleep(Duration::from_millis(160)).await;
    assert_eq!(
        ctrl.unload_calls.load(Ordering::SeqCst),
        unloads,
        "query-loaded model unloaded prematurely at backfill-only timeout"
    );

    let deadline2 = Instant::now() + Duration::from_secs(8);
    while ctrl.unload_calls.load(Ordering::SeqCst) <= unloads && Instant::now() < deadline2 {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(ctrl.unload_calls.load(Ordering::SeqCst), unloads + 1);

    daemon.stop().await;
}

#[tokio::test]
async fn query_succeeds_during_active_backfill_within_timeout() {
    let (_tmp, paths) = short_temp_paths();
    write_builtin_config(&paths, MODEL_E5);

    let ctrl = SemanticFakeController::new();
    let clock = Arc::new(AtomicI64::new(60_000));
    let cfg = base_config(&paths, &ctrl, clock)
        .with_vector_batch_token_budget(60)
        .with_vector_query_timeout(Duration::from_secs(2));
    let daemon = RunningDaemon::start(cfg);

    let agent = AgentClient::new(paths.clone());
    let human = HumanClient::new(paths.clone());
    wait_index_ready(&human).await;

    // Seed an initial memory and let it finish so the vector store is open and searchable.
    let _ = remember_and_approve(&agent, &human, "sem/bf0", "WAL anchor", "WAL anchor body.").await;
    wait_embedding(&human, |st| {
        st.state == EmbeddingState::Idle && st.entities_stored == 1
    })
    .await;

    // Arm barrier on backfill batch, enqueue several new memories, and run a concurrent query.
    let (entered_rx, release_tx) = ctrl.arm_barrier(EmbedKind::Document, "BACKFILL_TRIGGER");
    let _ = remember_and_approve(
        &agent,
        &human,
        "sem/bf1",
        "Backfill one",
        "BACKFILL_TRIGGER long text ".repeat(10).as_str(),
    )
    .await;
    let _ = remember_and_approve(
        &agent,
        &human,
        "sem/bf2",
        "Backfill two",
        "Extra backfill batch item ".repeat(10).as_str(),
    )
    .await;

    tokio::time::timeout(Duration::from_secs(5), entered_rx)
        .await
        .expect("backfill entered barrier")
        .expect("barrier channel");

    let human_clone = human.clone();
    let query_task = tokio::spawn(async move {
        human_clone
            .recall(&RecallRequest {
                queries: vec!["wal".into()],
                limit: 10,
                ..RecallRequest::default()
            })
            .await
            .unwrap()
    });

    // Release backfill barrier so query interleaves cleanly with ongoing backfill.
    release_tx.send(()).unwrap();
    let res = unwrap_ok(query_task.await.unwrap());
    assert_eq!(res.semantic, Some(true));
    assert_ne!(res.hits.len(), 0);

    wait_embedding(&human, |st| {
        st.state == EmbeddingState::Idle && st.entities_stored == 3
    })
    .await;

    daemon.stop().await;
}

#[tokio::test]
async fn query_interleaved_with_model_switch_hard_delete_and_shutdown() {
    let (_tmp, paths) = short_temp_paths();
    write_builtin_config(&paths, MODEL_E5);

    let ctrl = SemanticFakeController::new();
    let clock = Arc::new(AtomicI64::new(70_000));
    let cfg = base_config(&paths, &ctrl, clock).with_vector_query_timeout(Duration::from_secs(5));
    let daemon = RunningDaemon::start(cfg);

    let agent = AgentClient::new(paths.clone());
    let human = HumanClient::new(paths.clone());
    wait_index_ready(&human).await;

    let _m_kw = remember_and_approve(&agent, &human, "sem/sw0", "WAL switch", "WAL note.").await;
    let m_secret = remember_and_approve(
        &agent,
        &human,
        "sem/sw1",
        "Purge target",
        "SECRET_CANARY_TAG_ALPHA_9999",
    )
    .await;
    wait_embedding(&human, |st| {
        st.state == EmbeddingState::Idle && st.entities_stored == 2
    })
    .await;

    // --- Subcase A: model switch while a query is mid-embed ---
    // Old E5 query vectors must NOT be scanned against the new Qwen3 vector store.
    let (sw_entered, sw_release) = ctrl.arm_barrier(EmbedKind::Query, "wal");
    let human_a = human.clone();
    let query_a = tokio::spawn(async move {
        human_a
            .recall(&RecallRequest {
                queries: vec!["wal".into()],
                limit: 10,
                ..RecallRequest::default()
            })
            .await
            .unwrap()
    });

    tokio::time::timeout(Duration::from_secs(5), sw_entered)
        .await
        .expect("query A reached E5 embed barrier")
        .expect("barrier channel");

    write_builtin_config(&paths, MODEL_QWEN);
    let _ = human.embedding_reload().await.unwrap();
    wait_embedding(&human, |st| {
        st.state == EmbeddingState::Idle
            && st.model.as_deref() == Some(MODEL_QWEN)
            && st.entities_stored == 2
    })
    .await;

    sw_release.send(()).unwrap();
    let res_a = unwrap_ok(query_a.await.unwrap());
    // Spec mismatch forced clean keyword fallback instead of comparing E5 query against Qwen3 DB.
    assert_eq!(res_a.semantic, Some(false));

    // Next query uses Qwen3 cleanly and sees both hits.
    let res_qwen = unwrap_ok(
        human
            .recall(&RecallRequest {
                queries: vec!["wal".into()],
                limit: 10,
                ..RecallRequest::default()
            })
            .await
            .unwrap(),
    );
    assert_eq!(res_qwen.semantic, Some(true));
    assert_eq!(res_qwen.hits.len(), 2);

    // --- Subcase B: hard delete while a query is mid-embed ---
    let (del_entered, del_release) = ctrl.arm_barrier(EmbedKind::Query, "wal");
    let human_b = human.clone();
    let query_b = tokio::spawn(async move {
        human_b
            .recall(&RecallRequest {
                queries: vec!["wal".into()],
                limit: 10,
                ..RecallRequest::default()
            })
            .await
            .unwrap()
    });

    tokio::time::timeout(Duration::from_secs(5), del_entered)
        .await
        .expect("query B reached embed barrier")
        .expect("barrier channel");

    let PurgePlanOutcome::Planned(plan) = human
        .purge_plan(&HumanPurgePlanRequest {
            target: PurgeTarget::Memory(m_secret.clone()),
        })
        .await
        .unwrap()
        .outcome
    else {
        panic!("expected Planned");
    };
    let purged = human
        .purge(&HumanPurgeRequest {
            target: PurgeTarget::Memory(m_secret.clone()),
            plan_token: plan.plan_token,
        })
        .await
        .unwrap();
    assert!(matches!(purged.outcome, PurgeOutcome::Purged(_)));
    assert_eq!(
        purged.cleanup.as_ref().map(|c| &c.vectors_cleaned),
        Some(&CleanupStepStatus::Done)
    );

    del_release.send(()).unwrap();
    let res_b = unwrap_ok(query_b.await.unwrap());
    assert!(
        !memory_ids(&res_b).contains(&m_secret),
        "purged memory must never appear in interleaved recall result"
    );
    assert!(
        scan_vectors_dir_for_needle(&paths.vectors_dir(), m_secret.as_str().as_bytes()).is_empty(),
        "zero residual bytes allowed in vectors/ after purge"
    );

    // --- Subcase C: shutdown while a query is mid-embed ---
    let (stop_entered, stop_release) = ctrl.arm_barrier(EmbedKind::Query, "wal");
    let human_c = human.clone();
    let _query_c = tokio::spawn(async move {
        let _ = human_c
            .recall(&RecallRequest {
                queries: vec!["wal".into()],
                limit: 10,
                ..RecallRequest::default()
            })
            .await;
    });

    tokio::time::timeout(Duration::from_secs(5), stop_entered)
        .await
        .expect("query C reached embed barrier")
        .expect("barrier channel");

    let stop_task = tokio::spawn(daemon.stop());
    tokio::time::sleep(Duration::from_millis(40)).await;
    stop_release.send(()).unwrap();

    tokio::time::timeout(Duration::from_secs(5), stop_task)
        .await
        .expect("daemon shutdown hung while query was in flight")
        .expect("daemon stop task panicked");
}

#[tokio::test]
async fn daemon_pagination_handles_keyword_and_semantic_cursors_across_state_changes() {
    let (_tmp, paths) = short_temp_paths();
    write_builtin_config(&paths, MODEL_E5);

    let ctrl = SemanticFakeController::new();
    let clock = Arc::new(AtomicI64::new(80_000));
    let daemon = RunningDaemon::start(base_config(&paths, &ctrl, clock));

    let agent = AgentClient::new(paths.clone());
    let human = HumanClient::new(paths.clone());
    wait_index_ready(&human).await;

    for i in 0..4 {
        let _ = remember_and_approve(
            &agent,
            &human,
            &format!("sem/pg-kw-{i}"),
            &format!("WAL entry {i}"),
            &format!("WAL keyword body {i}."),
        )
        .await;
    }
    for i in 0..2 {
        let _ = remember_and_approve(
            &agent,
            &human,
            &format!("sem/pg-vec-{i}"),
            &format!("Semantic entry {i}"),
            &format!("Vector-only body TAG_ALPHA {i}."),
        )
        .await;
    }
    wait_embedding(&human, |st| {
        st.state == EmbeddingState::Idle && st.entities_stored == 6
    })
    .await;

    // 1. Force fallback on page 1 to obtain a keyword-only cursor while model is enabled.
    ctrl.set_query_mode(EmbedMode::RuntimeError("temporary_error"));
    let kw_p1 = unwrap_ok(
        human
            .recall(&RecallRequest {
                queries: vec!["wal".into()],
                limit: 2,
                ..RecallRequest::default()
            })
            .await
            .unwrap(),
    );
    assert_eq!(kw_p1.semantic, Some(false));
    let kw_cursor = kw_p1.next_cursor.clone().expect("keyword page 1 cursor");

    // Recover model via reload, then paginate using the keyword-only cursor:
    // page 2 MUST stay keyword-only without even invoking `embed(Query)`!
    ctrl.set_query_mode(EmbedMode::Ok);
    let _ = human.embedding_reload().await.unwrap();
    let embeds_before_kw_p2 = ctrl.query_embed_calls.load(Ordering::SeqCst);
    let kw_p2 = unwrap_ok(
        human
            .recall(&RecallRequest {
                queries: vec!["wal".into()],
                limit: 2,
                cursor: Some(kw_cursor),
                ..RecallRequest::default()
            })
            .await
            .unwrap(),
    );
    assert_eq!(kw_p2.semantic, Some(false));
    assert_eq!(
        ctrl.query_embed_calls.load(Ordering::SeqCst),
        embeds_before_kw_p2
    );
    let mut kw_all: Vec<MemoryId> = memory_ids(&kw_p1);
    kw_all.extend(memory_ids(&kw_p2));
    assert_eq!(kw_all.len(), 4);
    assert_eq!(kw_all.iter().collect::<HashSet<_>>().len(), 4);

    // 2. Fresh semantic pagination across all 6 hits (limit = 2).
    let mut sem_all = Vec::new();
    let mut cursor = None;
    let mut saved_sem_cursor = None;
    loop {
        let page = unwrap_ok(
            human
                .recall(&RecallRequest {
                    queries: vec!["wal".into()],
                    limit: 2,
                    cursor: cursor.clone(),
                    ..RecallRequest::default()
                })
                .await
                .unwrap(),
        );
        assert_eq!(page.semantic, Some(true));
        if saved_sem_cursor.is_none() {
            saved_sem_cursor.clone_from(&page.next_cursor);
        }
        sem_all.extend(memory_ids(&page));
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(sem_all.len(), 6);
    assert_eq!(sem_all.iter().collect::<HashSet<_>>().len(), 6);
    let sem_cursor = saved_sem_cursor.expect("semantic cursor");

    // 3. Using semantic cursor after turning model off -> CursorQueryMismatch.
    write_off_config(&paths);
    let _ = human.embedding_reload().await.unwrap();
    let mismatch = human
        .recall(&RecallRequest {
            queries: vec!["wal".into()],
            limit: 2,
            cursor: Some(sem_cursor),
            ..RecallRequest::default()
        })
        .await
        .unwrap();
    assert_eq!(
        mismatch,
        RecallOutcome::InvalidRequest(RecallInvalidReason::CursorQueryMismatch)
    );

    daemon.stop().await;
}

#[tokio::test]
async fn query_panic_discards_poisoned_instance_for_backfill_and_preserves_query_backoff() {
    let (_tmp, paths) = short_temp_paths();
    write_builtin_config(&paths, MODEL_E5);

    let ctrl = SemanticFakeController::new();
    let clock = Arc::new(AtomicI64::new(100_000));
    let cfg = base_config(&paths, &ctrl, Arc::clone(&clock))
        .with_vector_query_retry_bounds(Duration::from_secs(3), Duration::from_secs(30));
    let daemon = RunningDaemon::start(cfg);

    let agent = AgentClient::new(paths.clone());
    let human = HumanClient::new(paths.clone());
    wait_index_ready(&human).await;

    let _ = remember_and_approve(&agent, &human, "sem/qp1", "WAL qp1", "WAL qp1 note.").await;
    wait_embedding(&human, |st| {
        st.state == EmbeddingState::Idle && st.entities_stored == 1
    })
    .await;
    assert_eq!(ctrl.factory_calls.load(Ordering::SeqCst), 1);

    // Query panics and poisons instance #1's internal mutex.
    ctrl.set_query_mode(EmbedMode::Panic);
    let req = RecallRequest {
        queries: vec!["wal".into()],
        limit: 10,
        ..RecallRequest::default()
    };
    let r1 = unwrap_ok(human.recall(&req).await.unwrap());
    assert_eq!(r1.semantic, Some(false));
    let st_after_p1 = human.embedding().await.unwrap();
    let retry_1 = match st_after_p1.query_state {
        Some(EmbeddingQueryState::Paused {
            ref reason,
            retry_at_ms: Some(ts),
        }) if reason == "embedder_panicked" => ts,
        other => panic!("expected embedder_panicked pause, got {other:?}"),
    };
    assert_eq!(retry_1 - clock.load(Ordering::SeqCst), 3_000);

    // Backfill receives a new memory: must discard poisoned instance #1, rebuild instance #2,
    // and finish backfilling WITHOUT requiring a config reload.
    let _ = remember_and_approve(
        &agent,
        &human,
        "sem/qp2",
        "Backfill after query panic",
        "TAG_ALPHA survives query panic.",
    )
    .await;
    wait_embedding(&human, |st| {
        st.state == EmbeddingState::Idle && st.entities_stored == 2
    })
    .await;
    assert_eq!(ctrl.factory_calls.load(Ordering::SeqCst), 2);

    // Replacing the instance for backfill MUST NOT reset query backoff!
    let calls_before = ctrl.query_embed_calls.load(Ordering::SeqCst);
    let r_while_paused = unwrap_ok(human.recall(&req).await.unwrap());
    assert_eq!(r_while_paused.semantic, Some(false));
    assert_eq!(
        ctrl.query_embed_calls.load(Ordering::SeqCst),
        calls_before,
        "query pause must survive instance replacement"
    );

    // Once the first pause expires, another failure on the rebuilt instance must DOUBLE backoff.
    tokio::time::sleep(Duration::from_millis(3_100)).await;
    clock.store(100_500, Ordering::SeqCst);
    ctrl.set_query_mode(EmbedMode::RuntimeError("still_broken"));
    let r2 = unwrap_ok(human.recall(&req).await.unwrap());
    assert_eq!(r2.semantic, Some(false));
    assert_eq!(
        ctrl.query_embed_calls.load(Ordering::SeqCst),
        calls_before + 1
    );
    let st_after_p2 = human.embedding().await.unwrap();
    let retry_2 = match st_after_p2.query_state {
        Some(EmbeddingQueryState::Paused {
            retry_at_ms: Some(ts),
            ..
        }) => ts,
        other => panic!("expected doubled query pause, got {other:?}"),
    };
    assert_eq!(
        retry_2 - clock.load(Ordering::SeqCst),
        6_000,
        "backoff must double instead of resetting when embedder instance was rebuilt"
    );

    // Config reload clears query backoff and restores semantic search.
    ctrl.set_query_mode(EmbedMode::Ok);
    let _ = human.embedding_reload().await.unwrap();
    let r3 = unwrap_ok(human.recall(&req).await.unwrap());
    assert_eq!(r3.semantic, Some(true));
    assert_eq!(r3.hits.len(), 2);

    daemon.stop().await;
}

#[tokio::test]
async fn query_panic_with_idle_backfill_rebuilds_when_query_resumes() {
    let (_tmp, paths) = short_temp_paths();
    write_builtin_config(&paths, MODEL_E5);

    let ctrl = SemanticFakeController::new();
    let clock = Arc::new(AtomicI64::new(110_000));
    let cfg = base_config(&paths, &ctrl, clock)
        .with_vector_query_retry_bounds(Duration::from_millis(120), Duration::from_secs(1));
    let daemon = RunningDaemon::start(cfg);

    let agent = AgentClient::new(paths.clone());
    let human = HumanClient::new(paths.clone());
    wait_index_ready(&human).await;

    let _ = remember_and_approve(&agent, &human, "sem/qi1", "WAL qi1", "WAL qi1 body.").await;
    let _ = remember_and_approve(
        &agent,
        &human,
        "sem/qi2",
        "Semantic qi2",
        "Related TAG_ALPHA body.",
    )
    .await;
    wait_embedding(&human, |st| {
        st.state == EmbeddingState::Idle && st.entities_stored == 2
    })
    .await;
    assert_eq!(ctrl.factory_calls.load(Ordering::SeqCst), 1);

    // Query panics while backfill is completely idle (zero pending work).
    ctrl.set_query_mode(EmbedMode::Panic);
    let req = RecallRequest {
        queries: vec!["wal".into()],
        limit: 10,
        ..RecallRequest::default()
    };
    let r1 = unwrap_ok(human.recall(&req).await.unwrap());
    assert_eq!(r1.semantic, Some(false));
    assert!(matches!(
        human.embedding().await.unwrap().query_state,
        Some(EmbeddingQueryState::Paused { ref reason, .. }) if reason == "embedder_panicked"
    ));

    // Backfill still has zero pending work. After query pause expires, next query must trigger
    // rebuild and succeed with semantic hits.
    ctrl.set_query_mode(EmbedMode::Ok);
    tokio::time::sleep(Duration::from_millis(180)).await;
    let r2 = unwrap_ok(human.recall(&req).await.unwrap());
    assert_eq!(r2.semantic, Some(true));
    assert_eq!(r2.hits.len(), 2);
    assert_eq!(ctrl.factory_calls.load(Ordering::SeqCst), 2);

    daemon.stop().await;
}

#[tokio::test]
async fn backfill_panic_keeps_query_on_keywords_until_backfill_rebuilds() {
    let (_tmp, paths) = short_temp_paths();
    write_builtin_config(&paths, MODEL_E5);

    let ctrl = SemanticFakeController::new();
    let clock = Arc::new(AtomicI64::new(115_000));
    let cfg = base_config(&paths, &ctrl, clock)
        .with_vector_retry_bounds(Duration::from_secs(3), Duration::from_secs(30));
    let daemon = RunningDaemon::start(cfg);

    let agent = AgentClient::new(paths.clone());
    let human = HumanClient::new(paths.clone());
    wait_index_ready(&human).await;

    let _ = remember_and_approve(&agent, &human, "sem/bp1", "WAL bp1", "WAL bp1 body.").await;
    wait_embedding(&human, |st| {
        st.state == EmbeddingState::Idle && st.entities_stored == 1
    })
    .await;
    assert_eq!(ctrl.factory_calls.load(Ordering::SeqCst), 1);

    // Backfill panics on memory 2.
    ctrl.set_doc_mode(EmbedMode::Panic);
    let _ = remember_and_approve(
        &agent,
        &human,
        "sem/bp2",
        "Backfill panic target",
        "TAG_ALPHA triggers backfill panic.",
    )
    .await;
    wait_embedding(&human, |st| {
        matches!(st.state, EmbeddingState::Paused { ref reason, .. } if reason == "embedder_panicked")
    })
    .await;

    // While backfill is paused before rebuild, queries must stay keyword-only and not rebuild early.
    let req = RecallRequest {
        queries: vec!["wal".into()],
        limit: 10,
        ..RecallRequest::default()
    };
    let r1 = unwrap_ok(human.recall(&req).await.unwrap());
    assert_eq!(r1.semantic, Some(false));
    assert_eq!(ctrl.factory_calls.load(Ordering::SeqCst), 1);

    // Once backfill recovers and rebuilds after its retry pause, queries resume semantic search.
    ctrl.set_doc_mode(EmbedMode::Ok);
    wait_embedding(&human, |st| {
        st.state == EmbeddingState::Idle && st.entities_stored == 2
    })
    .await;
    assert_eq!(ctrl.factory_calls.load(Ordering::SeqCst), 2);
    let r2 = unwrap_ok(human.recall(&req).await.unwrap());
    assert_eq!(r2.semantic, Some(true));
    assert_eq!(r2.hits.len(), 2);

    daemon.stop().await;
}

#[tokio::test]
async fn timed_out_query_does_not_block_switch_disable_or_shutdown_and_unloads_on_finish() {
    let (_tmp, paths) = short_temp_paths();
    write_builtin_config(&paths, MODEL_E5);

    let ctrl = SemanticFakeController::new();
    let clock = Arc::new(AtomicI64::new(120_000));
    let cfg =
        base_config(&paths, &ctrl, clock).with_vector_query_timeout(Duration::from_millis(120));
    let daemon = RunningDaemon::start(cfg);

    let agent = AgentClient::new(paths.clone());
    let human = HumanClient::new(paths.clone());
    wait_index_ready(&human).await;

    let _ = remember_and_approve(&agent, &human, "sem/nb1", "WAL nb1", "WAL nb1 body.").await;
    let _ = remember_and_approve(
        &agent,
        &human,
        "sem/nb2",
        "Semantic nb2",
        "TAG_ALPHA nb2 body.",
    )
    .await;
    wait_embedding(&human, |st| {
        st.state == EmbeddingState::Idle && st.entities_stored == 2
    })
    .await;

    let req = RecallRequest {
        queries: vec!["wal".into()],
        limit: 10,
        ..RecallRequest::default()
    };

    // 1. Model switch while timed-out query holds E5's internal lock:
    let (e5_entered, e5_release) = ctrl.arm_barrier(EmbedKind::Query, "wal");
    let r1 = unwrap_ok(human.recall(&req).await.unwrap());
    assert_eq!(r1.semantic, Some(false));
    tokio::time::timeout(Duration::from_secs(2), e5_entered)
        .await
        .expect("E5 query entered barrier")
        .expect("barrier");
    // Backfill has work for the same model and must wait for the query where it can be stopped.
    let _ = remember_and_approve(&agent, &human, "sem/nb3", "WAL nb3", "WAL nb3 body.").await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    // Switch to Qwen WITHOUT releasing E5's query barrier -> reload & Qwen backfill must finish fast.
    write_builtin_config(&paths, MODEL_QWEN);
    // The barrier is still held, so a blocked reload would hit the client timeout (10 s).
    let reload_started = Instant::now();
    let _ = human.embedding_reload().await.unwrap();
    assert!(
        reload_started.elapsed() < Duration::from_secs(5),
        "model switch blocked on timed-out query"
    );
    wait_embedding(&human, |st| {
        st.state == EmbeddingState::Idle
            && st.model.as_deref() == Some(MODEL_QWEN)
            && st.entities_stored == 3
    })
    .await;
    assert_eq!(
        ctrl.instance_unload_count(0),
        0,
        "E5 cannot unload while query still holds it"
    );

    // Releasing the timed-out E5 query must cause that query to unload E5.
    e5_release.send(()).unwrap();
    let wait_e5_unload = Instant::now() + Duration::from_secs(2);
    while ctrl.instance_unload_count(0) < 1 && Instant::now() < wait_e5_unload {
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(
        ctrl.instance_unload_count(0),
        1,
        "last finishing query must unload retired E5 instance"
    );

    // Wait for permit to be released before starting next query.
    let wait_q = Instant::now() + Duration::from_secs(2);
    while ctrl.in_flight_queries.load(Ordering::SeqCst) > 0 && Instant::now() < wait_q {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // 2. Disable (`off`) while timed-out query holds Qwen's internal lock:
    let (qwen_entered, qwen_release) = ctrl.arm_barrier(EmbedKind::Query, "wal");
    let r2 = unwrap_ok(human.recall(&req).await.unwrap());
    assert_eq!(r2.semantic, Some(false));
    tokio::time::timeout(Duration::from_secs(2), qwen_entered)
        .await
        .expect("Qwen query entered barrier")
        .expect("barrier");

    write_off_config(&paths);
    let off_started = Instant::now();
    let st_off = human.embedding_reload().await.unwrap();
    assert_eq!(st_off.state, EmbeddingState::Off);
    assert!(
        off_started.elapsed() < Duration::from_secs(5),
        "disable blocked on timed-out query"
    );
    assert_eq!(ctrl.instance_unload_count(1), 0);

    qwen_release.send(()).unwrap();
    let wait_qwen_unload = Instant::now() + Duration::from_secs(2);
    while ctrl.instance_unload_count(1) < 1 && Instant::now() < wait_qwen_unload {
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(
        ctrl.instance_unload_count(1),
        1,
        "last finishing query must unload retired Qwen instance"
    );

    // 3. Shutdown while timed-out query holds E5 (#3)'s internal lock:
    write_builtin_config(&paths, MODEL_E5);
    let _ = human.embedding_reload().await.unwrap();
    wait_embedding(&human, |st| {
        st.state == EmbeddingState::Idle && st.model.as_deref() == Some(MODEL_E5)
    })
    .await;

    let (stop_entered, stop_release) = ctrl.arm_barrier(EmbedKind::Query, "wal");
    let r3 = unwrap_ok(human.recall(&req).await.unwrap());
    assert_eq!(r3.semantic, Some(false));
    tokio::time::timeout(Duration::from_secs(2), stop_entered)
        .await
        .expect("shutdown query entered barrier")
        .expect("barrier");
    let _ = remember_and_approve(&agent, &human, "sem/nb4", "WAL nb4", "WAL nb4 body.").await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    // `daemon.stop()` must complete promptly WITHOUT releasing the timed-out query barrier.
    tokio::time::timeout(Duration::from_secs(2), daemon.stop())
        .await
        .expect("daemon shutdown blocked on timed-out query");
    assert_eq!(ctrl.instance_unload_count(2), 0);

    // Once the orphaned query finishes, it still unloads the retired instance cleanly.
    stop_release.send(()).unwrap();
    let wait_stop_unload = Instant::now() + Duration::from_secs(2);
    while ctrl.instance_unload_count(2) < 1 && Instant::now() < wait_stop_unload {
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(ctrl.instance_unload_count(2), 1);
}

#[tokio::test]
async fn first_query_failure_still_marks_model_used_for_idle_unload() {
    let (_tmp, paths) = short_temp_paths();
    write_builtin_config(&paths, MODEL_E5);

    let ctrl = SemanticFakeController::new();
    let clock = Arc::new(AtomicI64::new(130_000));
    let cfg = base_config(&paths, &ctrl, clock)
        .with_vector_idle_unload(Duration::from_millis(60))
        .with_vector_query_idle_unload(Duration::from_millis(180));
    let daemon = RunningDaemon::start(cfg);

    let human = HumanClient::new(paths.clone());
    wait_index_ready(&human).await;
    wait_embedding(&human, |st| {
        st.state == EmbeddingState::Idle && st.query_state == Some(EmbeddingQueryState::Ready)
    })
    .await;
    // Backfill never ran because there are zero entities.
    assert_eq!(ctrl.doc_embed_calls.load(Ordering::SeqCst), 0);
    assert_eq!(ctrl.unload_calls.load(Ordering::SeqCst), 0);

    // First query enters the embedder (simulating model load success + inference failure).
    ctrl.set_query_mode(EmbedMode::RuntimeError("inference_failed"));
    let res = unwrap_ok(
        human
            .recall(&RecallRequest {
                queries: vec!["wal".into()],
                limit: 10,
                ..RecallRequest::default()
            })
            .await
            .unwrap(),
    );
    assert_eq!(res.semantic, Some(false));
    assert_eq!(ctrl.query_embed_calls.load(Ordering::SeqCst), 1);

    // Model must still be unloaded after `query_idle_unload` elapses.
    let deadline = Instant::now() + Duration::from_secs(2);
    while ctrl.unload_calls.load(Ordering::SeqCst) < 1 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        ctrl.unload_calls.load(Ordering::SeqCst),
        1,
        "model loaded during a failing first query must still be unloaded on idle"
    );

    daemon.stop().await;
}
