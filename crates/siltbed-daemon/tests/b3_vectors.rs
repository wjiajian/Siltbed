#![cfg(unix)]
#![allow(clippy::too_many_lines)]

//! Integration tests for optional background embedding worker, purge interleaving, failure
//! isolation, model switching, and clean shutdown (`docs/MODULES_AND_ACCESS.md` §4.5).

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use siltbed_api::agent::AgentClient;
use siltbed_core::api::agent::{AgentContext, AgentRecallRequest, AgentRememberRequest};
use siltbed_core::api::human::{
    EmbeddingState, EmbeddingStatus, HumanApproveRequest, HumanArchiveRequest,
    HumanPurgePlanRequest, HumanPurgeRequest, HumanReviewRequest,
};
use siltbed_core::api::maintenance::CleanupStepStatus;
use siltbed_core::api::memory::{ApproveOutcome, ArchiveOutcome, RememberOutcome};
use siltbed_core::api::purge::{PurgeOutcome, PurgePlanOutcome, PurgeTarget};
use siltbed_core::api::rpc::{BootstrapProjectSelector, ReadProjectSelector};
use siltbed_core::chunk::format_memory_index_text;
use siltbed_core::embedding::{EmbedKind, EmbedSpec};
use siltbed_core::hash::sha256;
use siltbed_core::ids::MemoryId;
use siltbed_core::model::{Category, Lifecycle, Scope, Stance};
use siltbed_core::paths::SiltbedPaths;
use siltbed_core::recall::RecallLayer;
use siltbed_daemon::{BoundDaemon, DaemonConfig, EmbedderFactory};
use siltbed_embed::catalog::BuiltinModel;
use siltbed_embed::{EmbedError, Embedder};
use siltbed_human_api::HumanClient;
use tokio::sync::oneshot;

const MODEL_E5: &str = "multilingual-e5-small";
const MODEL_QWEN: &str = "qwen3-embedding-0.6b";
const TEST_CWD: &str = "/work/siltbed-vectors-test";

#[derive(Clone)]
enum FakeMode {
    Ok,
    ModelMissing,
    RuntimeError(&'static str),
    Panic,
    FailAndBad {
        input_too_long: String,
        bad_vector: String,
    },
}

struct PauseGate {
    trigger_substring: String,
    entered: Mutex<Option<std::sync::mpsc::Sender<()>>>,
    release: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
}

struct FakeController {
    factory_calls: AtomicUsize,
    embed_texts_count: AtomicUsize,
    unload_calls: AtomicUsize,
    split_with_blank_part: AtomicBool,
    /// Split into parts of this many bytes (ASCII only), unless 0.
    split_bytes: AtomicUsize,
    largest_call_bytes: AtomicUsize,
    mode: Mutex<FakeMode>,
    embedded_texts: Mutex<Vec<String>>,
    pause_gate: Mutex<Option<Arc<PauseGate>>>,
}

impl FakeController {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            factory_calls: AtomicUsize::new(0),
            embed_texts_count: AtomicUsize::new(0),
            unload_calls: AtomicUsize::new(0),
            split_with_blank_part: AtomicBool::new(false),
            split_bytes: AtomicUsize::new(0),
            largest_call_bytes: AtomicUsize::new(0),
            mode: Mutex::new(FakeMode::Ok),
            embedded_texts: Mutex::new(Vec::new()),
            pause_gate: Mutex::new(None),
        })
    }

    fn set_mode(&self, mode: FakeMode) {
        *self.mode.lock().unwrap() = mode;
    }

    fn arm_pause(
        &self,
        trigger_substring: impl Into<String>,
    ) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *self.pause_gate.lock().unwrap() = Some(Arc::new(PauseGate {
            trigger_substring: trigger_substring.into(),
            entered: Mutex::new(Some(entered_tx)),
            release: Mutex::new(Some(release_rx)),
        }));
        (entered_rx, release_tx)
    }

    fn factory(self: &Arc<Self>) -> EmbedderFactory {
        let ctrl = Arc::clone(self);
        Arc::new(move |_models_dir: &Path, model: &'static BuiltinModel| {
            ctrl.factory_calls.fetch_add(1, Ordering::SeqCst);
            Arc::new(FakeEmbedder {
                spec: model.spec(),
                ctrl: Arc::clone(&ctrl),
            })
        })
    }
}

struct FakeEmbedder {
    spec: EmbedSpec,
    ctrl: Arc<FakeController>,
}

fn deterministic_vector(text: &str, dimensions: usize) -> Vec<f32> {
    let digest = sha256(text.as_bytes());
    let mut raw = Vec::with_capacity(dimensions);
    for idx in 0..dimensions {
        let b0 = digest[idx % digest.len()];
        let b1 = digest[(idx * 7 + 3) % digest.len()];
        let v = f32::from(b0) / 255.0 + f32::from(b1) / 512.0 + 0.01;
        raw.push(v);
    }
    // Normalize to unit length so raw stored f32 bytes match what `VectorStore` persists.
    let norm = raw
        .iter()
        .map(|x| f64::from(*x) * f64::from(*x))
        .sum::<f64>()
        .sqrt();
    raw.into_iter()
        .map(|x| {
            #[allow(clippy::cast_possible_truncation)]
            {
                (f64::from(x) / norm) as f32
            }
        })
        .collect()
}

fn vector_le_bytes(vec: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(vec.len() * 4);
    for &x in vec {
        out.extend_from_slice(&x.to_le_bytes());
    }
    out
}

impl Embedder for FakeEmbedder {
    fn spec(&self) -> &EmbedSpec {
        &self.spec
    }

    fn split<'a>(&self, text: &'a str) -> Result<Vec<&'a str>, EmbedError> {
        let mode = self.ctrl.mode.lock().unwrap().clone();
        match mode {
            FakeMode::ModelMissing => return Err(EmbedError::ModelMissing),
            FakeMode::RuntimeError(reason) => return Err(EmbedError::Runtime { reason }),
            FakeMode::Panic => panic!("synthetic split panic"),
            FakeMode::Ok | FakeMode::FailAndBad { .. } => {}
        }
        if text.trim().is_empty() {
            return Ok(Vec::new());
        }
        if self.ctrl.split_with_blank_part.load(Ordering::SeqCst)
            && let Some(pos) = text.find("   ")
        {
            return Ok(vec![&text[..pos], "   ", &text[pos + 3..]]);
        }
        let split_bytes = self.ctrl.split_bytes.load(Ordering::SeqCst);
        if split_bytes > 0 {
            return Ok(text
                .as_bytes()
                .chunks(split_bytes)
                .map(|part| std::str::from_utf8(part).unwrap())
                .collect());
        }
        Ok(vec![text])
    }

    fn embed(
        &self,
        _kind: EmbedKind,
        texts: &[&str],
        _deadline: Instant,
    ) -> Result<Vec<Vec<f32>>, EmbedError> {
        let gate = {
            let mut slot = self.ctrl.pause_gate.lock().unwrap();
            if slot
                .as_ref()
                .is_some_and(|g| texts.iter().any(|t| t.contains(&g.trigger_substring)))
            {
                slot.take()
            } else {
                None
            }
        };
        if let Some(g) = gate {
            if let Some(tx) = g.entered.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = g.release.lock().unwrap().take() {
                let _ = rx.recv_timeout(Duration::from_secs(10));
            }
        }

        let mode = self.ctrl.mode.lock().unwrap().clone();
        match mode {
            FakeMode::ModelMissing => return Err(EmbedError::ModelMissing),
            FakeMode::RuntimeError(reason) => return Err(EmbedError::Runtime { reason }),
            FakeMode::Panic => panic!("synthetic embed panic"),
            FakeMode::FailAndBad {
                ref input_too_long,
                ref bad_vector,
            } => {
                if texts.iter().any(|t| t.contains(input_too_long)) {
                    return Err(EmbedError::InputTooLong);
                }
                if texts.iter().any(|t| t.contains(bad_vector)) {
                    // Return NaN vector to exercise per-item bad output isolation.
                    return Ok(texts
                        .iter()
                        .map(|t| {
                            if t.contains(bad_vector) {
                                vec![f32::NAN; self.spec.dimensions]
                            } else {
                                deterministic_vector(t, self.spec.dimensions)
                            }
                        })
                        .collect());
                }
            }
            FakeMode::Ok => {}
        }

        self.ctrl
            .largest_call_bytes
            .fetch_max(texts.iter().map(|t| t.len()).sum(), Ordering::SeqCst);
        self.ctrl
            .embed_texts_count
            .fetch_add(texts.len(), Ordering::SeqCst);
        {
            let mut seen = self.ctrl.embedded_texts.lock().unwrap();
            for &t in texts {
                seen.push(t.to_owned());
            }
        }

        Ok(texts
            .iter()
            .map(|t| deterministic_vector(t, self.spec.dimensions))
            .collect())
    }

    fn unload(&self) {
        self.ctrl.unload_calls.fetch_add(1, Ordering::SeqCst);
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
        .prefix("sbv")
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
    let content = "version = 1\n\n[retrieval]\n";
    fs::write(paths.config_file(), content).unwrap();
}

fn fast_config(
    paths: &SiltbedPaths,
    ctrl: &Arc<FakeController>,
    clock: Arc<AtomicI64>,
) -> DaemonConfig {
    DaemonConfig::new(paths.clone())
        .with_clock(Arc::new(move || clock.load(Ordering::SeqCst)))
        .with_embedder_factory(ctrl.factory())
        .with_vector_min_pending(1)
        .with_vector_max_wait(Duration::from_millis(50))
        .with_vector_idle_unload(Duration::from_millis(120))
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

async fn remember_and_approve(
    agent: &AgentClient,
    human: &HumanClient,
    topic_key: &str,
    title: &str,
    body: &str,
) -> (MemoryId, siltbed_core::ids::VersionId) {
    let outcome = agent
        .remember(&AgentRememberRequest {
            context: AgentContext {
                provider: "claude_code".into(),
                native_session_id: Some("sess-vec-1".into()),
                t3_thread_id: None,
                cwd: Some(TEST_CWD.into()),
                git_remote: None,
                git_common_dir: None,
                git_branch: Some("main".into()),
            },
            scope: Scope::Project,
            project: BootstrapProjectSelector::Current,
            lifecycle: Lifecycle::Durable,
            topic_key: Some(topic_key.into()),
            memory_id: None,
            expected_version: None,
            supersedes_memory_id: None,
            category: Category::Workflow,
            stance: Stance::Affirmed,
            title: title.into(),
            body: body.into(),
            reason: "vector test".into(),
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
    let version_id = item.head_version_id.clone();
    let approved = human
        .approve(&HumanApproveRequest {
            memory_id: state.memory_id.clone(),
            version_id: item.head_version_id,
            content_hash: item.head_content_hash,
            supersede_decision: None,
            reason: Some("approved for test".into()),
            expected_state: None,
        })
        .await
        .expect("approve");
    assert!(matches!(approved, ApproveOutcome::Approved { .. }));
    (state.memory_id, version_id)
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

fn list_vector_db_files(vectors_dir: &Path) -> HashSet<String> {
    if !vectors_dir.exists() {
        return HashSet::new();
    }
    fs::read_dir(vectors_dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| {
            Path::new(name)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("db"))
        })
        .collect()
}

#[tokio::test]
async fn unconfigured_daemon_creates_nothing_and_never_calls_factory() {
    let (_tmp, paths) = short_temp_paths();
    let ctrl = FakeController::new();
    let clock = Arc::new(AtomicI64::new(10_000));
    let daemon = RunningDaemon::start(fast_config(&paths, &ctrl, clock));

    let agent = AgentClient::new(paths.clone());
    let human = HumanClient::new(paths.clone());
    wait_index_ready(&human).await;

    let _ = remember_and_approve(
        &agent,
        &human,
        "vec/unconfigured",
        "Keep WAL enabled",
        "SQLite always stays in WAL mode.",
    )
    .await;

    let status = human.embedding().await.unwrap();
    assert_eq!(status, EmbeddingStatus::off());
    assert_eq!(human.status().await.unwrap().embedding, Some(status));
    assert!(!paths.vectors_dir().exists());
    assert!(!paths.models_dir().exists());
    assert_eq!(ctrl.factory_calls.load(Ordering::SeqCst), 0);

    daemon.stop().await;
}

#[tokio::test]
async fn enabled_backfill_completes_without_changing_recall_and_unloads_after_idle() {
    let (_tmp, paths) = short_temp_paths();
    let ctrl = FakeController::new();
    let clock = Arc::new(AtomicI64::new(20_000));
    let daemon = RunningDaemon::start(fast_config(&paths, &ctrl, clock));

    let agent = AgentClient::new(paths.clone());
    let human = HumanClient::new(paths.clone());
    wait_index_ready(&human).await;

    let _ = remember_and_approve(
        &agent,
        &human,
        "vec/recall-same",
        "Checksums on downloads",
        "Always verify SHA-256 digests before moving model files into place.",
    )
    .await;

    let recall_req = AgentRecallRequest {
        context: AgentContext {
            provider: "claude_code".into(),
            native_session_id: Some("sess-vec-1".into()),
            t3_thread_id: None,
            cwd: Some(TEST_CWD.into()),
            git_remote: None,
            git_common_dir: None,
            git_branch: None,
        },
        queries: vec!["SHA-256".into()],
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

    let before_bytes = serde_json::to_vec(&agent.recall(&recall_req).await.unwrap()).unwrap();

    // Enable embedding and reload.
    write_builtin_config(&paths, MODEL_E5);
    let _ = human.embedding_reload().await.unwrap();

    let done = wait_embedding(&human, |st| {
        st.state == EmbeddingState::Idle
            && st.entities_stored == 1
            && st.vectors_stored >= 1
            && st.pending_memories == 0
            && st.pending_events == 0
    })
    .await;
    assert_eq!(done.model.as_deref(), Some(MODEL_E5));
    assert_eq!(done.dimensions, Some(384));
    assert!(done.file_bytes > 0);

    // Model unloads after backfill-only idle timeout (`120 ms` in test config).
    let deadline = Instant::now() + Duration::from_secs(3);
    while ctrl.unload_calls.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(ctrl.unload_calls.load(Ordering::SeqCst) >= 1);

    // Once enabled, recall uses semantic merge and reports `semantic = Some(true)`.
    let after = agent.recall(&recall_req).await.unwrap();
    let siltbed_core::api::search::RecallOutcome::Ok(after_res) = after else {
        panic!("expected RecallOutcome::Ok");
    };
    assert_eq!(after_res.semantic, Some(true));
    assert_eq!(after_res.hits.len(), 1);

    // Turning embeddings back off restores byte-for-byte identical baseline JSON.
    write_off_config(&paths);
    let _ = human.embedding_reload().await.unwrap();
    let restored_bytes = serde_json::to_vec(&agent.recall(&recall_req).await.unwrap()).unwrap();
    assert_eq!(before_bytes, restored_bytes);

    daemon.stop().await;
}

#[tokio::test]
async fn tracks_add_edit_archive_delete_and_resumes_after_restart_without_recomputing() {
    let (_tmp, paths) = short_temp_paths();
    write_builtin_config(&paths, MODEL_E5);

    let ctrl1 = FakeController::new();
    ctrl1.split_with_blank_part.store(true, Ordering::SeqCst);
    let clock = Arc::new(AtomicI64::new(30_000));
    let daemon1 = RunningDaemon::start(fast_config(&paths, &ctrl1, Arc::clone(&clock)));

    let agent = AgentClient::new(paths.clone());
    let human = HumanClient::new(paths.clone());
    wait_index_ready(&human).await;

    let (m1, m1_v1) = remember_and_approve(
        &agent,
        &human,
        "vec/m1",
        "First memory",
        "Alpha segment   Beta segment",
    )
    .await;
    let (m2, _) = remember_and_approve(
        &agent,
        &human,
        "vec/m2",
        "Second memory",
        "Archive me later please.",
    )
    .await;

    wait_embedding(&human, |st| {
        st.state == EmbeddingState::Idle
            && st.entities_stored == 2
            && st.pending_memories == 0
            && st.pending_events == 0
    })
    .await;

    // Verify blank middle split part was skipped and all embedded texts were trimmed.
    {
        let seen = ctrl1.embedded_texts.lock().unwrap();
        assert!(seen.iter().all(|s| !s.is_empty() && s == s.trim()));
    }

    // Archive M2 -> its vectors must be cleared cleanly.
    let archived = human
        .archive(&HumanArchiveRequest {
            memory_id: m2.clone(),
            expected_version: None,
            reason: "no longer needed".into(),
            expected_state: None,
        })
        .await
        .unwrap();
    assert!(matches!(archived, ArchiveOutcome::Archived { .. }));

    wait_embedding(&human, |st| {
        st.state == EmbeddingState::Idle
            && st.entities_stored == 1
            && st.pending_memories == 0
            && st.pending_events == 0
    })
    .await;

    // Update M1 -> new text gets computed while M1 stays stored.
    let rev_before = ctrl1.embed_texts_count.load(Ordering::SeqCst);
    let upd = agent
        .remember(&AgentRememberRequest {
            context: AgentContext {
                provider: "claude_code".into(),
                native_session_id: Some("sess-vec-1".into()),
                t3_thread_id: None,
                cwd: Some(TEST_CWD.into()),
                git_remote: None,
                git_common_dir: None,
                git_branch: Some("main".into()),
            },
            scope: Scope::Project,
            project: BootstrapProjectSelector::Current,
            lifecycle: Lifecycle::Durable,
            topic_key: Some("vec/m1".into()),
            memory_id: Some(m1.clone()),
            expected_version: Some(m1_v1),
            supersedes_memory_id: None,
            category: Category::Workflow,
            stance: Stance::Affirmed,
            title: "First memory updated".into(),
            body: "Updated body content for recomputation.".into(),
            reason: "edit test".into(),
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
    let RememberOutcome::Written { state: upd_st, .. } = upd else {
        panic!("expected Written update");
    };
    let rev = human
        .review(&HumanReviewRequest {
            memory_id: Some(m1.clone()),
            ..HumanReviewRequest::default()
        })
        .await
        .unwrap();
    let item = rev.items.into_iter().next().unwrap();
    assert!(matches!(
        human
            .approve(&HumanApproveRequest {
                memory_id: m1.clone(),
                version_id: upd_st.version_id,
                content_hash: item.head_content_hash,
                supersede_decision: None,
                reason: None,
                expected_state: None,
            })
            .await
            .unwrap(),
        ApproveOutcome::Approved { .. }
    ));

    wait_embedding(&human, |st| {
        st.state == EmbeddingState::Idle
            && st.entities_stored == 1
            && st.pending_memories == 0
            && st.pending_events == 0
            // The other conditions already held before the edit, so also wait for new work.
            && ctrl1.embed_texts_count.load(Ordering::SeqCst) > rev_before
    })
    .await;

    daemon1.stop().await;

    // Restart with a fresh counter: already-computed M1 must NOT be recomputed.
    let ctrl2 = FakeController::new();
    let daemon2 = RunningDaemon::start(fast_config(&paths, &ctrl2, clock));
    let agent2 = AgentClient::new(paths.clone());
    let human2 = HumanClient::new(paths.clone());
    wait_index_ready(&human2).await;

    wait_embedding(&human2, |st| {
        st.state == EmbeddingState::Idle && st.entities_stored == 1 && st.pending_memories == 0
    })
    .await;
    assert_eq!(ctrl2.embed_texts_count.load(Ordering::SeqCst), 0);

    // Adding a brand-new memory after restart computes only that new memory.
    let _ = remember_and_approve(
        &agent2,
        &human2,
        "vec/m3",
        "Third memory",
        "Fresh text after restart.",
    )
    .await;
    wait_embedding(&human2, |st| {
        st.state == EmbeddingState::Idle && st.entities_stored == 2 && st.pending_memories == 0
    })
    .await;
    assert_eq!(ctrl2.embed_texts_count.load(Ordering::SeqCst), 1);

    daemon2.stop().await;
}

#[tokio::test]
async fn hard_delete_interleaved_with_in_flight_batch_leaves_zero_bytes() {
    let (_tmp, paths) = short_temp_paths();
    write_builtin_config(&paths, MODEL_E5);

    let ctrl = FakeController::new();
    let clock = Arc::new(AtomicI64::new(40_000));
    let daemon = RunningDaemon::start(fast_config(&paths, &ctrl, clock));

    let agent = AgentClient::new(paths.clone());
    let human = HumanClient::new(paths.clone());
    wait_index_ready(&human).await;

    // Case A: pause in-flight batch after reading text & before commit -> purge & finish_purge
    // -> release batch -> zero residual bytes under `vectors/`.
    let canary_a = "CANARY_INFLIGHT_PURGE_ALPHA_9911";
    let (entered_rx, release_tx) = ctrl.arm_pause(canary_a);

    let (mem_a, _) =
        remember_and_approve(&agent, &human, "vec/purge-a", "In-flight canary", canary_a).await;

    // Wait deterministically until the worker is paused inside `embed()`.
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("worker reached embed pause point");

    // Reading status while a batch is blocked inside `embed()` must return immediately.
    let status_start = Instant::now();
    let mid_status = human.embedding().await.unwrap();
    assert_eq!(mid_status.state, EmbeddingState::Computing);
    assert!(status_start.elapsed() < Duration::from_secs(1));

    let plan_a = human
        .purge_plan(&HumanPurgePlanRequest {
            target: PurgeTarget::Memory(mem_a.clone()),
        })
        .await
        .unwrap();
    let PurgePlanOutcome::Planned(plan) = plan_a.outcome else {
        panic!("expected Planned");
    };
    let purge_a = human
        .purge(&HumanPurgeRequest {
            target: PurgeTarget::Memory(mem_a.clone()),
            plan_token: plan.plan_token,
        })
        .await
        .unwrap();
    assert!(matches!(purge_a.outcome, PurgeOutcome::Purged(_)));
    let cleanup_a = purge_a.cleanup.expect("cleanup report");
    assert!(cleanup_a.complete);
    assert_eq!(cleanup_a.vectors_cleaned, CleanupStepStatus::Done);

    // Release the in-flight batch and let it attempt `commit`.
    release_tx.send(()).unwrap();
    wait_embedding(&human, |st| {
        st.state == EmbeddingState::Idle
            && st.entities_stored == 0
            && st.vectors_stored == 0
            && st.pending_memories == 0
    })
    .await;

    let rendered_a = format_memory_index_text("In-flight canary", canary_a);
    let vec_bytes_a = vector_le_bytes(&deterministic_vector(&rendered_a, 384));
    let hash_bytes_a = sha256(rendered_a.as_bytes());
    assert_eq!(
        scan_vectors_dir_for_needle(&paths.vectors_dir(), mem_a.as_str().as_bytes()),
        Vec::<PathBuf>::new()
    );
    assert_eq!(
        scan_vectors_dir_for_needle(&paths.vectors_dir(), &hash_bytes_a),
        Vec::<PathBuf>::new()
    );
    assert_eq!(
        scan_vectors_dir_for_needle(&paths.vectors_dir(), &vec_bytes_a),
        Vec::<PathBuf>::new()
    );

    // Case B: commit first, verify canary bytes are stored, then purge & finish_purge -> zero bytes.
    let canary_b = "CANARY_COMMITTED_PURGE_BETA_8822";
    let (mem_b, _) =
        remember_and_approve(&agent, &human, "vec/purge-b", "Committed canary", canary_b).await;

    wait_embedding(&human, |st| {
        st.state == EmbeddingState::Idle && st.entities_stored == 1 && st.vectors_stored == 1
    })
    .await;
    let rendered_b = format_memory_index_text("Committed canary", canary_b);
    let vec_bytes_b = vector_le_bytes(&deterministic_vector(&rendered_b, 384));
    let hash_bytes_b = sha256(rendered_b.as_bytes());
    assert!(
        !scan_vectors_dir_for_needle(&paths.vectors_dir(), mem_b.as_str().as_bytes()).is_empty(),
        "expected entity id bytes in vector store before purge"
    );
    assert!(
        !scan_vectors_dir_for_needle(&paths.vectors_dir(), &hash_bytes_b).is_empty(),
        "expected text hash bytes in vector store before purge"
    );
    assert!(
        !scan_vectors_dir_for_needle(&paths.vectors_dir(), &vec_bytes_b).is_empty(),
        "expected vector bytes in vector store before purge"
    );

    let plan_b = human
        .purge_plan(&HumanPurgePlanRequest {
            target: PurgeTarget::Memory(mem_b.clone()),
        })
        .await
        .unwrap();
    let PurgePlanOutcome::Planned(plan) = plan_b.outcome else {
        panic!("expected Planned");
    };
    let purge_b = human
        .purge(&HumanPurgeRequest {
            target: PurgeTarget::Memory(mem_b.clone()),
            plan_token: plan.plan_token,
        })
        .await
        .unwrap();
    assert!(matches!(purge_b.outcome, PurgeOutcome::Purged(_)));
    let cleanup_b = purge_b.cleanup.expect("cleanup report");
    assert!(cleanup_b.complete);
    assert_eq!(cleanup_b.vectors_cleaned, CleanupStepStatus::Done);

    wait_embedding(&human, |st| {
        st.state == EmbeddingState::Idle && st.entities_stored == 0 && st.vectors_stored == 0
    })
    .await;

    assert_eq!(
        scan_vectors_dir_for_needle(&paths.vectors_dir(), mem_b.as_str().as_bytes()),
        Vec::<PathBuf>::new()
    );
    assert_eq!(
        scan_vectors_dir_for_needle(&paths.vectors_dir(), &hash_bytes_b),
        Vec::<PathBuf>::new()
    );
    assert_eq!(
        scan_vectors_dir_for_needle(&paths.vectors_dir(), &vec_bytes_b),
        Vec::<PathBuf>::new()
    );

    daemon.stop().await;
}

#[tokio::test]
async fn model_missing_error_and_panic_do_not_break_daemon_and_recover_on_reload() {
    let (_tmp, paths) = short_temp_paths();
    write_builtin_config(&paths, MODEL_E5);

    let ctrl = FakeController::new();
    ctrl.set_mode(FakeMode::ModelMissing);
    let clock = Arc::new(AtomicI64::new(50_000));
    let daemon = RunningDaemon::start(fast_config(&paths, &ctrl, clock));

    let agent = AgentClient::new(paths.clone());
    let human = HumanClient::new(paths.clone());
    wait_index_ready(&human).await;

    let _ = remember_and_approve(
        &agent,
        &human,
        "vec/fault-1",
        "Fault resilience",
        "Daemon recall and remember keep working when embeddings pause.",
    )
    .await;

    // ModelMissing -> paused with reason + retry timestamp.
    let paused_missing = wait_embedding(&human, |st| {
        matches!(
            &st.state,
            EmbeddingState::Paused {
                reason,
                retry_at_ms: Some(_),
            } if reason == "model_missing"
        )
    })
    .await;
    assert_eq!(paused_missing.entities_stored, 0);

    // Search and remember continue working normally.
    let recall_ok = agent
        .recall(&AgentRecallRequest {
            context: AgentContext {
                provider: "claude_code".into(),
                native_session_id: Some("sess-vec-1".into()),
                t3_thread_id: None,
                cwd: Some(TEST_CWD.into()),
                git_remote: None,
                git_common_dir: None,
                git_branch: None,
            },
            queries: vec!["resilience".into()],
            layer: RecallLayer::All,
            project: ReadProjectSelector::All,
            after: None,
            before: None,
            as_of: None,
            include_current_session: true,
            limit: 5,
            cursor: None,
            caller: None,
        })
        .await
        .unwrap();
    assert!(matches!(
        recall_ok,
        siltbed_core::api::search::RecallOutcome::Ok(_)
    ));

    // A paused worker does not keep the model in memory until the retry.
    let deadline = Instant::now() + Duration::from_secs(5);
    while ctrl.unload_calls.load(Ordering::SeqCst) == 0 {
        assert!(
            Instant::now() < deadline,
            "model stayed loaded while paused"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Runtime error -> paused with `runtime_error`.
    ctrl.set_mode(FakeMode::RuntimeError("device_lost"));
    let _ = human.embedding_reload().await.unwrap();
    wait_embedding(&human, |st| {
        matches!(
            &st.state,
            EmbeddingState::Paused { reason, .. } if reason == "runtime_error"
        )
    })
    .await;

    // Embedder panic -> caught, embedder dropped, paused with `embedder_panicked`.
    let factories_before_panic = ctrl.factory_calls.load(Ordering::SeqCst);
    ctrl.set_mode(FakeMode::Panic);
    let _ = human.embedding_reload().await.unwrap();
    wait_embedding(&human, |st| {
        matches!(
            &st.state,
            EmbeddingState::Paused { reason, .. } if reason == "embedder_panicked"
        )
    })
    .await;

    // Fix mode and reload -> factory rebuilds a fresh embedder and backfill finishes cleanly.
    ctrl.set_mode(FakeMode::Ok);
    let _ = human.embedding_reload().await.unwrap();
    wait_embedding(&human, |st| {
        st.state == EmbeddingState::Idle
            && st.entities_stored == 1
            && st.pending_memories == 0
            && st.pending_events == 0
    })
    .await;
    assert!(
        ctrl.factory_calls.load(Ordering::SeqCst) > factories_before_panic,
        "embedder must be recreated via factory after a panic"
    );

    daemon.stop().await;
}

#[tokio::test]
async fn one_long_entity_is_embedded_in_several_calls() {
    let (_tmp, paths) = short_temp_paths();
    write_builtin_config(&paths, MODEL_E5);

    let ctrl = FakeController::new();
    ctrl.split_bytes.store(100, Ordering::SeqCst);
    let clock = Arc::new(AtomicI64::new(55_000));
    let config = fast_config(&paths, &ctrl, clock).with_vector_batch_token_budget(150);
    let daemon = RunningDaemon::start(config);

    let agent = AgentClient::new(paths.clone());
    let human = HumanClient::new(paths.clone());
    wait_index_ready(&human).await;

    let words: Vec<String> = (0..500).map(|n| format!("word{n:04}")).collect();
    let body = words.join(" ");
    let _ = remember_and_approve(&agent, &human, "vec/long", "Long", &body).await;
    let status = wait_embedding(&human, |st| {
        st.state == EmbeddingState::Idle && st.entities_stored == 1
    })
    .await;
    assert!(status.vectors_stored >= 45, "{status:?}");
    let largest = ctrl.largest_call_bytes.load(Ordering::SeqCst);
    assert!((200..=300).contains(&largest), "{largest}");

    daemon.stop().await;
}

#[tokio::test]
async fn single_entity_failing_three_times_is_skipped_without_affecting_others() {
    let (_tmp, paths) = short_temp_paths();
    write_builtin_config(&paths, MODEL_E5);

    let ctrl = FakeController::new();
    ctrl.set_mode(FakeMode::FailAndBad {
        input_too_long: "TOO_LONG_ENTITY".into(),
        bad_vector: "POISON_ENTITY".into(),
    });
    let clock = Arc::new(AtomicI64::new(60_000));
    let daemon = RunningDaemon::start(fast_config(&paths, &ctrl, clock));

    let agent = AgentClient::new(paths.clone());
    let human = HumanClient::new(paths.clone());
    wait_index_ready(&human).await;

    let _ = remember_and_approve(
        &agent,
        &human,
        "vec/too-long",
        "Too long entity",
        "Contains TOO_LONG_ENTITY which triggers InputTooLong.",
    )
    .await;
    let _ = remember_and_approve(
        &agent,
        &human,
        "vec/bad",
        "Bad entity",
        "Contains POISON_ENTITY which triggers bad output.",
    )
    .await;
    let _ = remember_and_approve(
        &agent,
        &human,
        "vec/good",
        "Good entity",
        "Completely healthy memory text.",
    )
    .await;

    // Good entity succeeds; both bad entities fail 3 times each and are skipped without penalizing it.
    let st = wait_embedding(&human, |st| {
        st.state == EmbeddingState::Idle
            && st.entities_stored == 1
            && st.skipped_entities == 2
            && st.pending_memories == 0
    })
    .await;
    assert_eq!(st.vectors_stored, 1);

    // Reload resets failure counters; once healthy, previously skipped entities complete.
    ctrl.set_mode(FakeMode::Ok);
    let _ = human.embedding_reload().await.unwrap();
    wait_embedding(&human, |st| {
        st.state == EmbeddingState::Idle
            && st.entities_stored == 3
            && st.skipped_entities == 0
            && st.pending_memories == 0
    })
    .await;

    daemon.stop().await;
}

#[tokio::test]
async fn switch_model_prunes_old_store_off_keeps_files_and_purge_while_off_cleans_all() {
    let (_tmp, paths) = short_temp_paths();
    write_builtin_config(&paths, MODEL_E5);

    let ctrl = FakeController::new();
    let clock = Arc::new(AtomicI64::new(70_000));
    let daemon = RunningDaemon::start(fast_config(&paths, &ctrl, clock));

    let agent = AgentClient::new(paths.clone());
    let human = HumanClient::new(paths.clone());
    wait_index_ready(&human).await;

    let (mem_id, _) = remember_and_approve(
        &agent,
        &human,
        "vec/switch-1",
        "Model switch memory",
        "Keep this memory across model switches until purged.",
    )
    .await;

    wait_embedding(&human, |st| {
        st.state == EmbeddingState::Idle
            && st.model.as_deref() == Some(MODEL_E5)
            && st.entities_stored == 1
    })
    .await;

    let e5_dbs = list_vector_db_files(&paths.vectors_dir());
    assert_eq!(e5_dbs.len(), 1);

    // Switch to Qwen3: once backfill finishes, old E5 vector store is removed.
    write_builtin_config(&paths, MODEL_QWEN);
    let _ = human.embedding_reload().await.unwrap();
    wait_embedding(&human, |st| {
        st.state == EmbeddingState::Idle
            && st.model.as_deref() == Some(MODEL_QWEN)
            && st.dimensions == Some(1024)
            && st.entities_stored == 1
    })
    .await;

    let qwen_dbs = list_vector_db_files(&paths.vectors_dir());
    assert_eq!(qwen_dbs.len(), 1);
    assert_ne!(e5_dbs, qwen_dbs, "old model vector store must be removed");

    // Turn off: stops computing, leaves vector files intact on disk.
    write_off_config(&paths);
    let off_status = human.embedding_reload().await.unwrap();
    assert_eq!(off_status.state, EmbeddingState::Off);
    assert_eq!(
        list_vector_db_files(&paths.vectors_dir()),
        qwen_dbs,
        "turning embeddings off must preserve vector store files"
    );

    // Hard delete while off: `finish_purge` removes all vector store files.
    let plan = human
        .purge_plan(&HumanPurgePlanRequest {
            target: PurgeTarget::Memory(mem_id.clone()),
        })
        .await
        .unwrap();
    let PurgePlanOutcome::Planned(plan) = plan.outcome else {
        panic!("expected Planned");
    };
    let purged = human
        .purge(&HumanPurgeRequest {
            target: PurgeTarget::Memory(mem_id),
            plan_token: plan.plan_token,
        })
        .await
        .unwrap();
    assert!(matches!(purged.outcome, PurgeOutcome::Purged(_)));
    let cleanup = purged.cleanup.expect("cleanup report");
    assert!(cleanup.complete);
    assert_eq!(cleanup.vectors_cleaned, CleanupStepStatus::Done);
    assert!(
        list_vector_db_files(&paths.vectors_dir()).is_empty(),
        "purge while embeddings are off must remove all vector store files"
    );

    daemon.stop().await;
}

#[tokio::test]
async fn shutdown_stops_promptly_while_worker_is_waiting() {
    let (_tmp, paths) = short_temp_paths();
    write_builtin_config(&paths, MODEL_E5);

    let ctrl = FakeController::new();
    let clock = Arc::new(AtomicI64::new(80_000));
    // Large wait/min_pending so the worker stays parked in `Idle`/`Waiting`.
    let cfg = DaemonConfig::new(paths.clone())
        .with_clock(Arc::new(move || clock.load(Ordering::SeqCst)))
        .with_embedder_factory(ctrl.factory())
        .with_vector_min_pending(32)
        .with_vector_max_wait(Duration::from_mins(5))
        .with_vector_idle_unload(Duration::from_secs(60));
    let daemon = RunningDaemon::start(cfg);

    let human = HumanClient::new(paths.clone());
    wait_index_ready(&human).await;
    wait_embedding(&human, |st| st.state == EmbeddingState::Idle).await;

    let started = Instant::now();
    daemon.stop().await;
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "daemon shutdown took too long: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn shutdown_exits_promptly_when_long_entity_paused_in_first_group() {
    let (_tmp, paths) = short_temp_paths();
    write_builtin_config(&paths, MODEL_E5);

    let ctrl = FakeController::new();
    ctrl.split_bytes.store(100, Ordering::SeqCst);
    let (entered_rx, release_tx) = ctrl.arm_pause("word0000");
    let clock = Arc::new(AtomicI64::new(85_000));
    let config = fast_config(&paths, &ctrl, clock).with_vector_batch_token_budget(150);
    let daemon = RunningDaemon::start(config);

    let agent = AgentClient::new(paths.clone());
    let human = HumanClient::new(paths.clone());
    wait_index_ready(&human).await;

    let words: Vec<String> = (0..500).map(|n| format!("word{n:04}")).collect();
    let body = words.join(" ");
    let _ = remember_and_approve(&agent, &human, "vec/long-stop", "Long stop", &body).await;

    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("worker paused in first group");

    let stop_handle = tokio::spawn(daemon.stop());
    // Give shutdown a moment to mark `closing` before releasing the first group.
    tokio::time::sleep(Duration::from_millis(50)).await;
    release_tx.send(()).unwrap();

    tokio::time::timeout(Duration::from_secs(5), stop_handle)
        .await
        .expect("daemon did not shut down within 5s after pausing mid-batch")
        .expect("daemon stop task panicked");
}
