//! Real-model verification against precomputed Python reference vectors (`#[ignore]`).
//!
//! Run with:
//! `SILTBED_TEST_MODELS=/path/to/realmodels cargo test -p siltbed-embed --test real_models -- --ignored --nocapture`

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use siltbed_embed::catalog;
use siltbed_embed::files;
use siltbed_embed::{EmbedError, EmbedKind, Embedder, LocalEmbedder};

fn models_root() -> PathBuf {
    let raw = std::env::var("SILTBED_TEST_MODELS")
        .expect("set SILTBED_TEST_MODELS to run ignored real-model tests");
    PathBuf::from(raw)
}

fn cosine(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

#[cfg(target_os = "macos")]
fn footprint_summary() -> String {
    let pid = std::process::id().to_string();
    let Ok(out) = std::process::Command::new("/usr/bin/footprint")
        .args(["-p", &pid])
        .output()
    else {
        return "footprint_unavailable".to_owned();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find(|line| line.contains("Footprint"))
        .unwrap_or("footprint_unknown")
        .trim()
        .to_owned()
}

#[cfg(not(target_os = "macos"))]
fn footprint_summary() -> String {
    "n/a".to_owned()
}

fn contains_special_marker(text: &str) -> bool {
    text.contains("<s>") || text.contains("</s>") || text.contains("<|endoftext|>")
}

fn parse_vec_matrix(val: &serde_json::Value) -> Vec<Vec<f32>> {
    #[allow(clippy::cast_possible_truncation)]
    val.as_array()
        .unwrap()
        .iter()
        .map(|row| {
            row.as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_f64().unwrap() as f32)
                .collect()
        })
        .collect()
}

fn check_queries(
    embedder: &LocalEmbedder,
    model_name: &str,
    texts: &[&str],
    q_cpu: &[Vec<f32>],
    min_cosine: f32,
    deadline: Instant,
) -> (f32, usize, Duration) {
    let mut query_min = 1.0_f32;
    let mut query_compared = 0usize;
    let mut query_latencies = Vec::new();
    for (idx, &text) in texts.iter().enumerate() {
        let trimmed = text.trim();
        let t_q = Instant::now();
        let vec = embedder
            .embed(EmbedKind::Query, &[trimmed], deadline)
            .expect("query embed")
            .remove(0);
        query_latencies.push(t_q.elapsed());

        if trimmed.is_empty() || trimmed != text || contains_special_marker(trimmed) {
            continue;
        }
        let sim = cosine(&vec, &q_cpu[idx]);
        query_min = query_min.min(sim);
        query_compared += 1;
        assert!(
            sim >= min_cosine,
            "[{model_name}] query[{idx}] cosine {sim:.6} < {min_cosine}"
        );
    }
    query_latencies.sort();
    let p50 = query_latencies[query_latencies.len() / 2];
    (query_min, query_compared, p50)
}

fn check_documents(
    embedder: &LocalEmbedder,
    model_name: &str,
    texts: &[&str],
    d_cpu: &[Vec<f32>],
    min_cosine: f32,
    deadline: Instant,
) -> (f32, usize, usize, Duration) {
    let mut doc_min = 1.0_f32;
    let mut doc_compared = 0usize;
    let mut doc_over_limit = 0usize;
    let t_docs = Instant::now();
    for (idx, &text) in texts.iter().enumerate() {
        let trimmed = text.trim();
        if trimmed.is_empty() || contains_special_marker(trimmed) {
            continue;
        }
        match embedder.embed(EmbedKind::Document, &[trimmed], deadline) {
            Ok(mut vecs) => {
                let vec = vecs.remove(0);
                if trimmed == text {
                    let sim = cosine(&vec, &d_cpu[idx]);
                    doc_min = doc_min.min(sim);
                    doc_compared += 1;
                    assert!(
                        sim >= min_cosine,
                        "[{model_name}] doc[{idx}] cosine {sim:.6} < {min_cosine}"
                    );
                }
            }
            Err(EmbedError::InputTooLong) => {
                doc_over_limit += 1;
                let chunks = embedder.split(trimmed).expect("split over-limit text");
                assert_eq!(chunks.concat(), trimmed);
                let chunk_vecs = embedder
                    .embed(EmbedKind::Document, &chunks, deadline)
                    .expect("embed split chunks");
                assert_eq!(chunk_vecs.len(), chunks.len());
            }
            Err(other) => panic!("[{model_name}] unexpected doc[{idx}] error: {other}"),
        }
    }
    (doc_min, doc_compared, doc_over_limit, t_docs.elapsed())
}

fn run_real_model_check(model_name: &str, min_cosine: f32) {
    let root = models_root();
    let model = catalog::find(model_name).expect("builtin model in catalog");

    let t_verify = Instant::now();
    files::verify(&root, model).expect("real model files must match catalog sizes and SHA-256");
    eprintln!(
        "[{model_name}] verify ok in {:?}, before load: {}",
        t_verify.elapsed(),
        footprint_summary()
    );

    let ref_path = root.join(format!("ref-{model_name}.json"));
    let reference: serde_json::Value =
        serde_json::from_slice(&fs::read(&ref_path).expect("read reference json"))
            .expect("parse reference json");
    let texts: Vec<&str> = reference["texts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    let d_cpu = parse_vec_matrix(&reference["d_cpu"]);
    let q_cpu = parse_vec_matrix(&reference["q_cpu"]);

    let embedder = LocalEmbedder::new(&root, model);
    let deadline = Instant::now() + Duration::from_secs(300);

    let t_load = Instant::now();
    let _ = embedder
        .embed(EmbedKind::Query, &["warm up"], deadline)
        .expect("warmup query");
    eprintln!(
        "[{model_name}] load+warmup {:?}, loaded: {}",
        t_load.elapsed(),
        footprint_summary()
    );

    let (query_min, query_compared, p50) =
        check_queries(&embedder, model_name, &texts, &q_cpu, min_cosine, deadline);
    let (doc_min, doc_compared, doc_over_limit, docs_elapsed) =
        check_documents(&embedder, model_name, &texts, &d_cpu, min_cosine, deadline);

    let batch_inputs: Vec<&str> = texts
        .iter()
        .copied()
        .map(str::trim)
        .filter(|t| {
            !t.is_empty()
                && !contains_special_marker(t)
                && embedder.split(t).is_ok_and(|c| c.len() == 1)
        })
        .collect();
    let t_batch = Instant::now();
    let batch_vecs = embedder
        .embed(EmbedKind::Document, &batch_inputs, deadline)
        .expect("batch embed");
    let batch_elapsed = t_batch.elapsed();
    assert_eq!(batch_vecs.len(), batch_inputs.len());

    let loaded_mem = footprint_summary();
    embedder.unload();
    std::thread::sleep(Duration::from_secs(1));
    let unloaded_mem = footprint_summary();

    eprintln!(
        "[{model_name}] query_min={query_min:.6} ({query_compared} compared, p50={p50:?}) \
         doc_min={doc_min:.6} ({doc_compared} compared, {doc_over_limit} split, single_loop={docs_elapsed:?}) \
         batch({} items)={batch_elapsed:?} | loaded={loaded_mem} | unloaded_1s={unloaded_mem}",
        batch_inputs.len()
    );
}

#[test]
#[ignore = "requires SILTBED_TEST_MODELS pointing to downloaded real models"]
fn real_multilingual_e5_small_matches_reference() {
    run_real_model_check("multilingual-e5-small", 0.9999);
}

#[test]
#[ignore = "requires SILTBED_TEST_MODELS pointing to downloaded real models"]
fn real_qwen3_embedding_06b_matches_reference() {
    run_real_model_check("qwen3-embedding-0.6b", 0.999);
}
