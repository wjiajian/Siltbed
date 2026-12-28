//! Gate 5: Incremental index vs full rebuild equivalence across randomized mutations (§3.16).

use std::fs;
use std::time::Duration;

use siltbed_core::api::human::{
    HumanApproveRequest, HumanArchiveRequest, HumanDismissRequest, HumanPinRequest,
    HumanPurgePlanRequest, HumanPurgeRequest, HumanRestoreRequest, HumanReviewRequest,
    HumanRevokeRequest, HumanUnpinRequest,
};
use siltbed_core::api::memory::{
    ApproveOutcome, ArchiveOutcome, PinOutcome, RememberOutcome, RestoreOutcome, UnpinOutcome,
};
use siltbed_core::api::purge::{PurgeOutcome, PurgePlanOutcome, PurgeTarget};
use siltbed_core::api::rpc::BootstrapProjectSelector;
use siltbed_core::api::search::{RecallHitItem, RecallOutcome, RecallRequest};
use siltbed_core::ids::{EventId, MemoryId, VersionId};
use siltbed_core::model::{Category, MatchQuality, Scope, Stance};
use siltbed_core::recall::{RecallLayer, RecallProjectFilter};
use siltbed_human_api::HumanClient;

use crate::common::{
    DeterministicRng, TestEnv, append_lines, claude_session_path, claude_user_line_at,
    codex_session_meta_line, codex_session_path, codex_user_line, init_fake_git_repo,
    offset_utc_rfc3339, sample_remember_req, wait_daemon_ready, wait_index_caught_up,
    wait_index_ready, wait_settled,
};

const CLAUDE_SESS: &str = "77777777-7777-4777-8777-777777777777";
const CODEX_SESS: &str = "019488a0-5001-7000-8000-000000000001";

#[derive(Debug, PartialEq, Eq)]
struct BitExactHit {
    item: RecallHitItem,
    score_bits: u64,
    coverage_bits: u64,
}

#[derive(Debug, PartialEq, Eq)]
struct BitExactPage {
    match_quality: Option<MatchQuality>,
    has_next_cursor: bool,
    hits: Vec<BitExactHit>,
}

async fn run_paginated_query(human: &HumanClient, base: &RecallRequest) -> Vec<BitExactPage> {
    let mut pages = Vec::new();
    let mut cursor = None;
    loop {
        let mut req = base.clone();
        req.cursor = cursor;
        let RecallOutcome::Ok(res) = human.recall(&req).await.expect("recall query") else {
            panic!("expected RecallOutcome::Ok for {base:?}");
        };
        let has_next_cursor = res.next_cursor.is_some();
        let hits = res
            .hits
            .into_iter()
            .map(|h| BitExactHit {
                item: h.item,
                score_bits: h.score.to_bits(),
                coverage_bits: h.coverage.to_bits(),
            })
            .collect();
        pages.push(BitExactPage {
            match_quality: res.match_quality,
            has_next_cursor,
            hits,
        });
        if !has_next_cursor {
            break;
        }
        cursor = res.next_cursor;
    }
    pages
}

struct TrackedMemory {
    id: MemoryId,
    head_version: VersionId,
    topic: String,
    pinned: bool,
    archived: bool,
    has_effective: bool,
    scope: Scope,
    project_idx: usize,
}

async fn run_gate5(seed: u64, steps: usize) {
    let env = TestEnv::new("sbg5");
    let mut rng = DeterministicRng::new(seed);

    let repo_a = env.dir_path().join("repo-idx-a");
    let repo_b = env.dir_path().join("repo-idx-b");
    init_fake_git_repo(&repo_a, "https://github.com/example/idx-a.git", "main");
    init_fake_git_repo(&repo_b, "https://github.com/example/idx-b.git", "main");
    let cwds = [
        repo_a.to_str().unwrap().to_string(),
        repo_b.to_str().unwrap().to_string(),
    ];

    let vocab = [
        "sqlite",
        "wal_checkpoint",
        "v3.51.3",
        "src/store/index.rs",
        "camelCaseToken",
        "分布式缓存",
        "检索排序",
        "硬删除墓碑",
        "rust_workspace",
        "tokio_runtime",
        "FTS5Tokenizer",
        "迁移脚本",
    ];

    let claude_path = claude_session_path(&env.home, "-repo-idx-a", CLAUDE_SESS);
    let codex_path = codex_session_path(&env.home, "2026/12/24", "2026-12-24T12-00-00", CODEX_SESS);
    append_lines(
        &codex_path,
        &codex_session_meta_line(
            CODEX_SESS,
            &cwds[1],
            "Codex Desktop",
            "user",
            &offset_utc_rfc3339(-1_000),
        ),
    );

    let mut daemon = env.spawn_daemon(false, None);
    let agent = env.agent();
    let human = env.human();
    wait_daemon_ready(&human).await;
    wait_index_ready(&human).await;

    let mut memories: Vec<TrackedMemory> = Vec::new();
    let mut claude_ev_seq = 0usize;
    let mut codex_ord = 1i64;
    let mut mem_seq = 0usize;

    for step in 0..steps {
        let pick_words = |rng: &mut DeterministicRng, n: usize| -> String {
            (0..n)
                .map(|_| vocab[rng.gen_usize(vocab.len())])
                .collect::<Vec<_>>()
                .join(" ")
        };

        let op = if memories.len() < 8 {
            0
        } else {
            rng.gen_usize(10)
        };

        match op {
            // Create a new memory (project or global).
            0..=2 => {
                mem_seq += 1;
                let proj_idx = rng.gen_usize(2);
                let is_global = rng.gen_usize(4) == 0;
                let scope = if is_global {
                    Scope::Global
                } else {
                    Scope::Project
                };
                let topic = format!("g5/topic-{mem_seq}");
                let words = pick_words(&mut rng, 4);
                let mut req = sample_remember_req(
                    &cwds[proj_idx],
                    &format!("Memory #{mem_seq} {words}"),
                    &format!("Body #{mem_seq} step {step}: {words} extra detail."),
                    Some(&topic),
                );
                req.scope = scope;
                req.project = if is_global {
                    BootstrapProjectSelector::Global
                } else {
                    BootstrapProjectSelector::Current
                };
                req.category = match rng.gen_usize(5) {
                    0 => Category::Preference,
                    1 => Category::Decision,
                    2 => Category::Fact,
                    3 => Category::Lesson,
                    _ => Category::Workflow,
                };
                req.stance = if rng.gen_usize(5) == 0 {
                    Stance::Rejected
                } else {
                    Stance::Affirmed
                };
                if let RememberOutcome::Written { state, .. } = agent.remember(&req).await.unwrap()
                {
                    memories.push(TrackedMemory {
                        id: state.memory_id,
                        head_version: state.version_id,
                        topic,
                        pinned: false,
                        archived: false,
                        has_effective: state.is_effective,
                        scope,
                        project_idx: proj_idx,
                    });
                }
            }
            // Update an existing unpinned, unarchived memory.
            3 => {
                let idx = rng.gen_usize(memories.len());
                let m = &mut memories[idx];
                if !m.pinned && !m.archived {
                    let words = pick_words(&mut rng, 4);
                    let mut req = sample_remember_req(
                        &cwds[m.project_idx],
                        &format!("Updated step {step} {words}"),
                        &format!("Updated body step {step}: {words}."),
                        Some(&m.topic),
                    );
                    req.scope = m.scope;
                    req.project = if m.scope == Scope::Global {
                        BootstrapProjectSelector::Global
                    } else {
                        BootstrapProjectSelector::Current
                    };
                    req.memory_id = Some(m.id.clone());
                    req.expected_version = Some(m.head_version.clone());
                    if let RememberOutcome::Written { state, .. } =
                        agent.remember(&req).await.unwrap()
                    {
                        m.head_version = state.version_id;
                    }
                }
            }
            // Approve or dismiss a pending memory.
            4..=5 => {
                let rev = human.review(&HumanReviewRequest::default()).await.unwrap();
                if !rev.items.is_empty() {
                    let item = &rev.items[rng.gen_usize(rev.items.len())];
                    if rng.gen_usize(3) != 0 {
                        if matches!(
                            human
                                .approve(&HumanApproveRequest {
                                    memory_id: item.memory_id.clone(),
                                    version_id: item.head_version_id.clone(),
                                    content_hash: item.head_content_hash,
                                    supersede_decision: None,
                                    reason: None,
                                    expected_state: None,
                                })
                                .await
                                .unwrap(),
                            ApproveOutcome::Approved { .. }
                        ) && let Some(m) = memories.iter_mut().find(|m| m.id == item.memory_id)
                        {
                            m.has_effective = true;
                        }
                    } else {
                        let _ = human
                            .dismiss(&HumanDismissRequest {
                                memory_id: item.memory_id.clone(),
                                version_id: item.head_version_id.clone(),
                                reason: None,
                                expected_state: None,
                            })
                            .await
                            .unwrap();
                    }
                }
            }
            // Pin / unpin / revoke / archive / restore.
            6 => {
                let idx = rng.gen_usize(memories.len());
                let m = &mut memories[idx];
                if m.archived {
                    if matches!(
                        human
                            .restore(&HumanRestoreRequest {
                                memory_id: m.id.clone(),
                                reason: None,
                                expected_state: None,
                            })
                            .await
                            .unwrap(),
                        RestoreOutcome::Restored { .. }
                    ) {
                        m.archived = false;
                    }
                } else if m.pinned {
                    if matches!(
                        human
                            .unpin(&HumanUnpinRequest {
                                memory_id: m.id.clone(),
                                reason: None,
                                expected_state: None,
                            })
                            .await
                            .unwrap(),
                        UnpinOutcome::Unpinned { .. }
                    ) {
                        m.pinned = false;
                    }
                } else if m.has_effective && rng.gen_usize(3) == 0 {
                    if matches!(
                        human
                            .pin(&HumanPinRequest {
                                memory_id: m.id.clone(),
                                reason: None,
                                expected_state: None,
                            })
                            .await
                            .unwrap(),
                        PinOutcome::Pinned { .. }
                    ) {
                        m.pinned = true;
                    }
                } else if m.has_effective && rng.gen_usize(4) == 0 {
                    let _ = human
                        .revoke(&HumanRevokeRequest {
                            memory_id: m.id.clone(),
                            reason: None,
                            expected_state: None,
                        })
                        .await
                        .unwrap();
                    m.has_effective = false;
                    m.pinned = false;
                } else if matches!(
                    human
                        .archive(&HumanArchiveRequest {
                            memory_id: m.id.clone(),
                            expected_version: Some(m.head_version.clone()),
                            reason: "randomized archive".to_string(),
                            expected_state: None,
                        })
                        .await
                        .unwrap(),
                    ArchiveOutcome::Archived { .. }
                ) {
                    m.archived = true;
                    m.pinned = false;
                }
            }
            // Append transcript events across both vendors and scan.
            7..=8 => {
                let words = pick_words(&mut rng, 4);
                let ts = offset_utc_rfc3339(-500 + i64::try_from(step).unwrap());
                if rng.gen_usize(2) == 0 {
                    claude_ev_seq += 1;
                    append_lines(
                        &claude_path,
                        &claude_user_line_at(
                            &cwds[0],
                            CLAUDE_SESS,
                            &format!("g5-cl-{claude_ev_seq}"),
                            &ts,
                            true,
                            &format!("Claude transcript #{claude_ev_seq}: {words}"),
                        ),
                    );
                } else {
                    append_lines(
                        &codex_path,
                        &codex_user_line(
                            codex_ord,
                            &format!("g5-cx-{codex_ord}"),
                            &ts,
                            &format!("Codex transcript #{codex_ord}: {words}"),
                        ),
                    );
                    codex_ord += 1;
                }
                if step % 6 == 0 {
                    let _ = human.scan().await.unwrap();
                }
            }
            // Hard-delete a memory or an event.
            _ => {
                if memories.len() > 6 && rng.gen_usize(2) == 0 {
                    let idx = rng.gen_usize(memories.len());
                    let m = memories.remove(idx);
                    let target = PurgeTarget::Memory(m.id);
                    if let PurgePlanOutcome::Planned(plan) = human
                        .purge_plan(&HumanPurgePlanRequest {
                            target: target.clone(),
                        })
                        .await
                        .unwrap()
                        .outcome
                    {
                        let resp = human
                            .purge(&HumanPurgeRequest {
                                target,
                                plan_token: plan.plan_token,
                            })
                            .await
                            .unwrap();
                        assert!(matches!(resp.outcome, PurgeOutcome::Purged(_)));
                    }
                } else {
                    let _ = human.scan().await.unwrap();
                    let _ = wait_index_caught_up(&human).await;
                    let RecallOutcome::Ok(ev_page) = human
                        .recall(&RecallRequest {
                            queries: Vec::new(),
                            layer: RecallLayer::Transcripts,
                            projects: RecallProjectFilter::All,
                            limit: 5,
                            ..RecallRequest::default()
                        })
                        .await
                        .unwrap()
                    else {
                        panic!("expected Ok");
                    };
                    if let Some(RecallHitItem::Event(ev)) = ev_page.hits.first().map(|h| &h.item) {
                        let eid: EventId = ev.event_id.clone();
                        let target = PurgeTarget::Event(eid);
                        if let PurgePlanOutcome::Planned(plan) = human
                            .purge_plan(&HumanPurgePlanRequest {
                                target: target.clone(),
                            })
                            .await
                            .unwrap()
                            .outcome
                        {
                            let _ = human
                                .purge(&HumanPurgeRequest {
                                    target,
                                    plan_token: plan.plan_token,
                                })
                                .await
                                .unwrap();
                        }
                    }
                }
            }
        }
    }

    // Finish all ingestion, verification, and incremental indexing.
    let final_scan = human.scan().await.unwrap();
    assert_eq!(final_scan.source_errors, Vec::new());
    let status_inc = wait_settled(&human).await;
    assert!(status_inc.store.events > 0);
    assert_ne!(status_inc.projects, Vec::new());

    let proj_a_id = status_inc.projects[0].project_id.clone();

    // Build a diverse query suite covering single/multi queries, CJK, identifiers, versions,
    // queryless enumeration, layer/project filters, human-only states, and tight pagination.
    let queries = vec![
        RecallRequest {
            queries: vec!["sqlite".to_string()],
            layer: RecallLayer::All,
            projects: RecallProjectFilter::All,
            limit: 3,
            ..RecallRequest::default()
        },
        RecallRequest {
            queries: vec!["分布式缓存".to_string(), "v3.51.3".to_string()],
            layer: RecallLayer::All,
            projects: RecallProjectFilter::All,
            limit: 2,
            ..RecallRequest::default()
        },
        RecallRequest {
            queries: vec!["src/store/index.rs camelCaseToken".to_string()],
            layer: RecallLayer::All,
            projects: RecallProjectFilter::Only(proj_a_id.clone()),
            limit: 3,
            ..RecallRequest::default()
        },
        RecallRequest {
            queries: vec!["硬删除墓碑 迁移脚本".to_string()],
            layer: RecallLayer::Refined,
            projects: RecallProjectFilter::All,
            include_human_only_states: true,
            limit: 2,
            ..RecallRequest::default()
        },
        RecallRequest {
            queries: vec!["wal_checkpoint tokio_runtime".to_string()],
            layer: RecallLayer::Transcripts,
            projects: RecallProjectFilter::All,
            limit: 3,
            ..RecallRequest::default()
        },
        RecallRequest {
            queries: vec!["FTS5Tokenizer".to_string()],
            layer: RecallLayer::Refined,
            projects: RecallProjectFilter::GlobalOnly,
            limit: 5,
            ..RecallRequest::default()
        },
        RecallRequest {
            queries: vec!["NONEXISTENT_ABSENT_QUERY_TERM_ZZZZ".to_string()],
            layer: RecallLayer::All,
            projects: RecallProjectFilter::All,
            limit: 10,
            ..RecallRequest::default()
        },
        // Queryless enumeration with tight pagination across all layers.
        RecallRequest {
            queries: Vec::new(),
            layer: RecallLayer::All,
            projects: RecallProjectFilter::All,
            limit: 4,
            ..RecallRequest::default()
        },
        RecallRequest {
            queries: Vec::new(),
            layer: RecallLayer::Refined,
            projects: RecallProjectFilter::All,
            include_human_only_states: true,
            limit: 3,
            ..RecallRequest::default()
        },
        RecallRequest {
            queries: Vec::new(),
            layer: RecallLayer::Transcripts,
            projects: RecallProjectFilter::Only(proj_a_id),
            limit: 3,
            ..RecallRequest::default()
        },
    ];

    // 1. Capture incremental index results.
    let mut incremental_results = Vec::with_capacity(queries.len());
    for q in &queries {
        incremental_results.push(run_paginated_query(&human, q).await);
    }
    // Sanity check: the suite exercised a multi-page full-text search (not just queryless
    // enumeration) through to its final page, plus MatchQuality::None.
    assert!(
        queries
            .iter()
            .zip(incremental_results.iter())
            .any(|(q, pages)| {
                !q.queries.is_empty()
                    && pages.len() >= 2
                    && pages
                        .last()
                        .is_some_and(|last| !last.has_next_cursor && !last.hits.is_empty())
            }),
        "expected at least one non-empty-query search to span multiple pages through the final page"
    );
    assert!(
        incremental_results
            .iter()
            .any(|pages| pages[0].match_quality == Some(MatchQuality::None)),
        "expected at least one MatchQuality::None result"
    );

    // 2. Shut down daemon, delete `index.db` (+ sidecars), restart, and wait for full rebuild.
    let _ = human.shutdown().await.unwrap();
    assert!(daemon.wait_exit(Duration::from_secs(10)).success());
    for name in ["index.db", "index.db-wal", "index.db-shm"] {
        let p = env.paths.root().join(name);
        if p.exists() {
            fs::remove_file(p).unwrap();
        }
    }

    daemon = env.spawn_daemon(false, None);
    wait_daemon_ready(&human).await;
    let status_rebuilt = wait_settled(&human).await;
    assert_eq!(status_rebuilt.store.latest_seq, status_inc.store.latest_seq);
    assert_eq!(status_rebuilt.index_lag, Some(0));

    // 3. Re-run the exact same query suite and compare bit-for-bit.
    for (idx, (q, expected_pages)) in queries.iter().zip(incremental_results.iter()).enumerate() {
        let rebuilt_pages = run_paginated_query(&human, q).await;
        assert_eq!(
            rebuilt_pages, *expected_pages,
            "query #{idx} ({q:?}) differed between incremental index and full rebuild"
        );
    }

    daemon.stop();
}

#[tokio::test]
async fn gate5_incremental_index_matches_full_rebuild_bit_for_bit() {
    run_gate5(0x5117_BED5_0005, 55).await;
}

#[tokio::test]
#[ignore = "heavier randomized mutation sequence (§3.16)"]
async fn gate5_incremental_index_matches_full_rebuild_heavy() {
    run_gate5(0x5117_BED5_9999, 200).await;
}
