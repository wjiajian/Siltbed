//! Gate 1: Crash-safe transcript ingestion & recovery across all three vendors (§3.16).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::Path;
use std::time::Duration;

use siltbed_core::api::human::{HumanOpenRequest, HumanReviewRequest};
use siltbed_core::api::memory::RememberOutcome;
use siltbed_core::api::read::ProjectSummary;
use siltbed_core::api::rpc::{OpenOutcome, OpenTarget};
use siltbed_core::api::search::{RecallHitItem, RecallOutcome, RecallRequest};
use siltbed_core::ids::ProjectId;
use siltbed_core::ingest::ProjectAliasKind;
use siltbed_core::model::{
    AuthorKind, EffectiveBasis, HeadState, ProjectKind, Scope, SourceState, TranscriptRole,
};
use siltbed_core::recall::{RecallLayer, RecallProjectFilter};
use siltbed_human_api::HumanClient;

use crate::common::{
    DeterministicRng, TestEnv, agy_log_path, agy_model_line, agy_user_line, append_lines,
    claude_assistant_text_line, claude_fork_header_line, claude_session_path, claude_subagent_path,
    claude_user_line_at, codex_archived_zst_path, codex_assistant_line, codex_session_meta_line,
    codex_session_path, codex_user_line, copy_dir_recursive, init_fake_git_repo, init_t3_db,
    insert_t3_message, insert_t3_project, insert_t3_provider_thread, insert_t3_thread,
    offset_utc_rfc3339, sample_remember_req, wait_daemon_ready, wait_index_ready, wait_settled,
    write_zst_file,
};

const CLAUDE_MAIN_SESS: &str = "11111111-1111-4111-8111-111111111111";
const CLAUDE_FORK_SESS: &str = "22222222-2222-4222-8222-222222222222";
const CODEX_ROTATE_UUID: &str = "019488a0-1001-7000-8000-000000000001";
const CODEX_ZST_UUID: &str = "019488a0-1002-7000-8000-000000000002";
const CODEX_T3_UUID: &str = "019488a0-1003-7000-8000-000000000003";
const AGY_CONV_ID: &str = "agy-gate1-conv";

const VERBATIM_RULE_CLAUDE: &str = "Always verify WAL truncation after hard deleting records.";
const VERBATIM_RULE_T3: &str = "Always keep synthetic test transcripts out of developer home.";
const INVALID_SHORT_QUOTE: &str = "Always.";

type AliasList = Vec<(ProjectAliasKind, String)>;

#[derive(Debug, PartialEq, Eq)]
struct CanonicalProject {
    name: String,
    kind: ProjectKind,
    aliases: AliasList,
}

#[derive(Debug, PartialEq, Eq)]
struct CanonicalEvent {
    sessions: Vec<(String, String, i64, Option<AliasList>)>,
    role: TranscriptRole,
    author_kind: AuthorKind,
    occurred_at: Option<i64>,
    text: String,
}

#[derive(Debug, PartialEq, Eq)]
struct CanonicalMemory {
    topic_key: Option<String>,
    scope: Scope,
    project: Option<AliasList>,
    head_state: HeadState,
    effective_basis: Option<EffectiveBasis>,
    unverified: bool,
    title: String,
    body: String,
    evidence: Vec<(i64, Option<String>, SourceState)>,
}

#[derive(Debug, Default)]
struct ExpectedSession {
    label: &'static str,
    event_count: usize,
    representative_texts: Vec<String>,
}

/// Independent expected counts accumulated while generating synthetic vendor logs,
/// never derived from daemon or store output.
#[derive(Debug, Default)]
struct ExpectedIngest {
    sessions: BTreeMap<(String, String), ExpectedSession>,
    unique_events_by_provider: BTreeMap<String, usize>,
    total_unique_events: usize,
    fork_shared_events: usize,
}

impl ExpectedIngest {
    fn record_events(
        &mut self,
        provider: &str,
        native_session_id: &str,
        label: &'static str,
        count: usize,
        unique_delta: usize,
        representative: Option<String>,
    ) {
        let entry = self
            .sessions
            .entry((provider.to_string(), native_session_id.to_string()))
            .or_insert_with(|| ExpectedSession {
                label,
                event_count: 0,
                representative_texts: Vec::new(),
            });
        assert_eq!(entry.label, label);
        entry.event_count += count;
        if let Some(text) = representative {
            entry.representative_texts.push(text);
        }
        *self
            .unique_events_by_provider
            .entry(provider.to_string())
            .or_insert(0) += unique_delta;
        self.total_unique_events += unique_delta;
    }
}

fn assert_snapshot_matches_expected_ingest(snapshot: &StoreSnapshot, expected: &ExpectedIngest) {
    assert_eq!(
        snapshot.sessions,
        expected.sessions.len(),
        "total session count must match generated synthetic sessions"
    );
    assert_eq!(
        snapshot.events, expected.total_unique_events,
        "store.events must match total generated unique events"
    );
    assert_eq!(
        snapshot.transcripts.len(),
        expected.total_unique_events,
        "enumerated transcript events must match total generated unique events"
    );

    let mut actual_by_session: BTreeMap<(String, String), Vec<&CanonicalEvent>> = BTreeMap::new();
    let mut actual_unique_by_provider: BTreeMap<String, usize> = BTreeMap::new();
    let mut actual_fork_shared = 0usize;

    for ev in &snapshot.transcripts {
        let providers: BTreeSet<&str> = ev.sessions.iter().map(|s| s.0.as_str()).collect();
        assert_eq!(
            providers.len(),
            1,
            "every event must belong to exactly one provider, got {providers:?}"
        );
        let provider = providers.into_iter().next().unwrap().to_string();
        *actual_unique_by_provider.entry(provider).or_insert(0) += 1;

        let mut has_main = false;
        let mut has_fork = false;
        for (prov, sid, _, _) in &ev.sessions {
            actual_by_session
                .entry((prov.clone(), sid.clone()))
                .or_default()
                .push(ev);
            if prov == "claude_code" && sid == CLAUDE_MAIN_SESS {
                has_main = true;
            }
            if prov == "claude_code" && sid == CLAUDE_FORK_SESS {
                has_fork = true;
            }
        }
        if has_main && has_fork {
            actual_fork_shared += 1;
        }
    }

    let expected_keys: BTreeSet<&(String, String)> = expected.sessions.keys().collect();
    let actual_keys: BTreeSet<&(String, String)> = actual_by_session.keys().collect();
    assert_eq!(
        actual_keys, expected_keys,
        "observed (provider, session) set must match all generated sources, archives, forks, and subagents"
    );

    // Check per-provider session counts and unique event counts.
    for provider in ["claude_code", "codex", "antigravity"] {
        let exp_sessions = expected
            .sessions
            .keys()
            .filter(|(p, _)| p == provider)
            .count();
        let act_sessions = actual_by_session
            .keys()
            .filter(|(p, _)| p == provider)
            .count();
        assert_eq!(
            act_sessions, exp_sessions,
            "provider {provider} session count mismatch"
        );

        let exp_events = expected
            .unique_events_by_provider
            .get(provider)
            .copied()
            .unwrap_or(0);
        let act_events = actual_unique_by_provider
            .get(provider)
            .copied()
            .unwrap_or(0);
        assert_eq!(
            act_events, exp_events,
            "provider {provider} unique event count mismatch"
        );
    }

    // Check every individual session (each vendor, .zst archive, rotated .zst, fork, subagent).
    for (key, exp) in &expected.sessions {
        let events = &actual_by_session[key];
        assert_eq!(
            events.len(),
            exp.event_count,
            "session {} ({}:{}) event count mismatch",
            exp.label,
            key.0,
            key.1
        );
        for needle in &exp.representative_texts {
            assert!(
                events.iter().any(|ev| ev.text.contains(needle)),
                "session {} ({}:{}) missing representative text {needle:?}",
                exp.label,
                key.0,
                key.1
            );
        }
    }

    // Check forked session shares the copied prefix with its parent session.
    assert_eq!(
        actual_fork_shared, expected.fork_shared_events,
        "shared event count between Claude main and forked session mismatch"
    );

    // Check subagent event is attributed as Agent (never Human) and T3 event is Human.
    let sub_key = (
        "claude_code".to_string(),
        format!("{CLAUDE_MAIN_SESS}:agent-worker1"),
    );
    assert!(
        actual_by_session[&sub_key]
            .iter()
            .all(|ev| ev.author_kind == AuthorKind::Agent),
        "subagent events must be attributed as Agent"
    );
    let t3_key = ("codex".to_string(), CODEX_T3_UUID.to_string());
    assert!(
        actual_by_session[&t3_key]
            .iter()
            .any(|ev| ev.text.contains(VERBATIM_RULE_T3) && ev.author_kind == AuthorKind::Human),
        "T3-managed Codex user message must be attributed as Human"
    );
}

#[derive(Debug, PartialEq, Eq)]
struct StoreSnapshot {
    sessions: usize,
    events: usize,
    active_memories: usize,
    pending_reviews: usize,
    issues: Vec<(String, usize)>,
    projects: Vec<CanonicalProject>,
    transcripts: Vec<CanonicalEvent>,
    memories: Vec<CanonicalMemory>,
    review_titles_and_states: Vec<(String, HeadState)>,
}

fn project_alias_map(projects: &[ProjectSummary]) -> HashMap<ProjectId, AliasList> {
    let mut map = HashMap::new();
    for p in projects {
        let mut aliases: AliasList = p
            .path_aliases
            .iter()
            .map(|a| (a.kind, a.path.clone()))
            .collect();
        aliases.sort();
        map.insert(p.project_id.clone(), aliases);
    }
    map
}

/// Read the entire observable state of a daemon exclusively through `HumanClient` public APIs.
async fn snapshot_via_public_api(human: &HumanClient) -> StoreSnapshot {
    let status = wait_settled(human).await;
    let proj_map = project_alias_map(&status.projects);

    let mut projects: Vec<CanonicalProject> = status
        .projects
        .iter()
        .map(|p| {
            let mut aliases = proj_map.get(&p.project_id).cloned().unwrap_or_default();
            aliases.sort();
            CanonicalProject {
                name: p.name.clone(),
                kind: p.kind,
                aliases,
            }
        })
        .collect();
    projects.sort_by(|a, b| {
        a.name
            .cmp(&b.name)
            .then_with(|| a.aliases.cmp(&b.aliases))
            .then_with(|| a.kind.as_str().cmp(b.kind.as_str()))
    });

    let mut issues: Vec<(String, usize)> = status
        .store
        .issues
        .iter()
        .map(|i| (i.code.clone(), i.count))
        .collect();
    issues.sort();

    // Enumerate every transcript event across all pages.
    let mut transcripts = Vec::new();
    let mut cursor = None;
    loop {
        let RecallOutcome::Ok(page) = human
            .recall(&RecallRequest {
                queries: Vec::new(),
                layer: RecallLayer::Transcripts,
                projects: RecallProjectFilter::All,
                limit: 50,
                cursor,
                ..RecallRequest::default()
            })
            .await
            .expect("recall transcripts")
        else {
            panic!("expected RecallOutcome::Ok for transcripts");
        };
        for hit in page.hits {
            let RecallHitItem::Event(ev) = hit.item else {
                panic!("unexpected memory item in transcript enumeration");
            };
            let mut sessions: Vec<(String, String, i64, Option<AliasList>)> = ev
                .sessions
                .into_iter()
                .map(|s| {
                    let proj = s.project_id.and_then(|pid| proj_map.get(&pid).cloned());
                    (s.provider, s.native_session_id, s.ordinal, proj)
                })
                .collect();
            sessions.sort();
            transcripts.push(CanonicalEvent {
                sessions,
                role: ev.role,
                author_kind: ev.author_kind,
                occurred_at: ev.occurred_at,
                text: ev.snippet.text,
            });
        }
        if page.next_cursor.is_none() {
            break;
        }
        cursor = page.next_cursor;
    }
    transcripts.sort_by(|a, b| {
        a.sessions
            .cmp(&b.sessions)
            .then_with(|| a.occurred_at.cmp(&b.occurred_at))
            .then_with(|| a.role.as_str().cmp(b.role.as_str()))
            .then_with(|| a.author_kind.as_str().cmp(b.author_kind.as_str()))
            .then_with(|| a.text.cmp(&b.text))
    });

    // Enumerate every memory (including human-only states) and expand via `open`.
    let mut memory_ids = Vec::new();
    let mut cursor = None;
    loop {
        let RecallOutcome::Ok(page) = human
            .recall(&RecallRequest {
                queries: Vec::new(),
                layer: RecallLayer::Refined,
                projects: RecallProjectFilter::All,
                include_human_only_states: true,
                limit: 50,
                cursor,
                ..RecallRequest::default()
            })
            .await
            .expect("recall refined")
        else {
            panic!("expected RecallOutcome::Ok for refined");
        };
        for hit in page.hits {
            let RecallHitItem::Memory(m) = hit.item else {
                panic!("unexpected event item in refined enumeration");
            };
            memory_ids.push(m.memory_id);
        }
        if page.next_cursor.is_none() {
            break;
        }
        cursor = page.next_cursor;
    }

    let mut memories = Vec::new();
    for mid in memory_ids {
        let OpenOutcome::Memory(detail) = human
            .open(&HumanOpenRequest {
                target: OpenTarget::Memory {
                    memory_id: mid,
                    version_id: None,
                },
                include_human_only_states: true,
            })
            .await
            .expect("open memory")
        else {
            panic!("expected OpenOutcome::Memory");
        };
        let proj = detail
            .project_id
            .and_then(|pid| proj_map.get(&pid).cloned());
        let mut evidence: Vec<(i64, Option<String>, SourceState)> = detail
            .version
            .evidence
            .into_iter()
            .map(|e| (e.ord, e.quote, e.source_state))
            .collect();
        evidence.sort_by_key(|e| e.0);
        memories.push(CanonicalMemory {
            topic_key: detail.topic_key,
            scope: detail.scope,
            project: proj,
            head_state: detail.head_state,
            effective_basis: detail.effective_basis,
            unverified: detail.unverified,
            title: detail.version.title,
            body: detail.version.body,
            evidence,
        });
    }
    memories.sort_by(|a, b| {
        a.topic_key
            .cmp(&b.topic_key)
            .then_with(|| a.title.cmp(&b.title))
            .then_with(|| a.body.cmp(&b.body))
    });

    // Enumerate pending review queue.
    let mut review_titles_and_states = Vec::new();
    let mut rev_cursor = None;
    loop {
        let page = human
            .review(&HumanReviewRequest {
                cursor: rev_cursor,
                ..HumanReviewRequest::default()
            })
            .await
            .expect("review");
        for item in page.items {
            review_titles_and_states.push((item.head_title, item.head_state));
        }
        if page.next_cursor.is_none() {
            break;
        }
        rev_cursor = page.next_cursor;
    }
    review_titles_and_states
        .sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.as_str().cmp(b.1.as_str())));

    StoreSnapshot {
        sessions: status.store.sessions,
        events: status.store.events,
        active_memories: status.store.active_memories,
        pending_reviews: status.store.pending_reviews,
        issues,
        projects,
        transcripts,
        memories,
        review_titles_and_states,
    }
}

fn append_claude_chunk(path: &Path, cwd: &str, session_id: &str, start_idx: usize, count: usize) {
    let mut buf = String::new();
    let pad = "synthetic_gate1_claude_padding_payload_".repeat(8);
    for i in start_idx..(start_idx + count) {
        let ts = offset_utc_rfc3339(-3_600 + i64::try_from(i).unwrap());
        buf.push_str(&claude_user_line_at(
            cwd,
            session_id,
            &format!("cl-u-{i:04}"),
            &ts,
            true,
            &format!("Claude gate1 prompt #{i:04}: {pad}"),
        ));
        buf.push_str(&claude_assistant_text_line(
            cwd,
            session_id,
            &format!("cl-a-{i:04}"),
            &format!("cl-msg-{i:04}"),
            &ts,
            &format!("Claude gate1 reply #{i:04}: acknowledged."),
        ));
    }
    append_lines(path, &buf);
}

fn build_codex_lines(start_idx: usize, count: usize, tag: &str) -> String {
    let mut buf = String::new();
    let pad = "synthetic_gate1_codex_padding_payload_".repeat(8);
    for i in start_idx..(start_idx + count) {
        let ord_u = i64::try_from(i * 2 + 1).unwrap();
        let ord_a = ord_u + 1;
        let ts = offset_utc_rfc3339(-3_000 + i64::try_from(i).unwrap());
        buf.push_str(&codex_user_line(
            ord_u,
            &format!("{tag}-u-{i:04}"),
            &ts,
            &format!("Codex {tag} user turn #{i:04}: {pad}"),
        ));
        buf.push_str(&codex_assistant_line(
            ord_a,
            &format!("{tag}-a-{i:04}"),
            &ts,
            &format!("Codex {tag} answer #{i:04}."),
        ));
    }
    buf
}

fn append_agy_chunk(path: &Path, start_step: i64, pairs: i64) {
    let mut buf = String::new();
    let pad = "synthetic_gate1_agy_padding_payload_".repeat(8);
    for p in 0..pairs {
        let s_u = start_step + p * 2;
        let s_m = s_u + 1;
        let ts = offset_utc_rfc3339(-2_400 + s_u);
        buf.push_str(&agy_user_line(
            s_u,
            &ts,
            true,
            &format!("Antigravity gate1 turn #{s_u:04}: {pad}"),
        ));
        buf.push_str(&agy_model_line(
            s_m,
            &ts,
            "DONE",
            &format!("Antigravity gate1 model reply #{s_m:04}."),
            None,
        ));
    }
    append_lines(path, &buf);
}

async fn submit_gate1_memories(env: &TestEnv, repo_alpha_cwd: &str, repo_beta_cwd: &str) {
    let agent = env.agent();

    // 1. Valid human_verbatim rule referencing Claude main session.
    let mut r1 = sample_remember_req(
        repo_alpha_cwd,
        "WAL truncation rule",
        VERBATIM_RULE_CLAUDE,
        Some("gate1/wal-rule"),
    );
    r1.context.native_session_id = Some(CLAUDE_MAIN_SESS.to_string());
    r1.quote = Some(VERBATIM_RULE_CLAUDE.to_string());
    let out1 = agent.remember(&r1).await.expect("remember r1");
    assert!(matches!(out1, RememberOutcome::Written { .. }));

    // 2. Valid human_verbatim rule referencing T3-attributed Codex session.
    let mut r2 = sample_remember_req(
        repo_beta_cwd,
        "T3 isolation rule",
        VERBATIM_RULE_T3,
        Some("gate1/t3-rule"),
    );
    r2.context.provider = "codex".to_string();
    r2.context.native_session_id = Some(CODEX_T3_UUID.to_string());
    r2.quote = Some(VERBATIM_RULE_T3.to_string());
    let out2 = agent.remember(&r2).await.expect("remember r2");
    assert!(matches!(out2, RememberOutcome::Written { .. }));

    // 3. Invalid short quote that must stay proposed in both stores.
    let mut r3 = sample_remember_req(
        repo_alpha_cwd,
        "Too short quote stays proposed",
        "Short quote body",
        Some("gate1/short-quote"),
    );
    r3.context.native_session_id = Some(CLAUDE_MAIN_SESS.to_string());
    r3.quote = Some(INVALID_SHORT_QUOTE.to_string());
    let out3 = agent.remember(&r3).await.expect("remember r3");
    assert!(matches!(out3, RememberOutcome::Written { .. }));
}

async fn run_gate1(seed: u64, rounds: usize, pairs_per_chunk: usize) {
    let shared_repos = tempfile::Builder::new()
        .prefix("sbg1r")
        .tempdir_in("/tmp")
        .unwrap();
    let repo_alpha = shared_repos.path().join("repo-alpha");
    let repo_beta = shared_repos.path().join("repo-beta");
    init_fake_git_repo(&repo_alpha, "https://github.com/example/alpha.git", "main");
    init_fake_git_repo(&repo_beta, "https://github.com/example/beta.git", "main");
    let alpha_cwd = repo_alpha.to_str().unwrap().to_string();
    let beta_cwd = repo_beta.to_str().unwrap().to_string();

    let env_killed = TestEnv::new("sbg1k");
    let mut rng = DeterministicRng::new(seed);

    let claude_main_path = claude_session_path(&env_killed.home, "-repo-alpha", CLAUDE_MAIN_SESS);
    let claude_fork_path = claude_session_path(&env_killed.home, "-repo-alpha", CLAUDE_FORK_SESS);
    let claude_sub_path =
        claude_subagent_path(&env_killed.home, "-repo-alpha", CLAUDE_MAIN_SESS, "worker1");
    let codex_active_path = codex_session_path(
        &env_killed.home,
        "2026/12/24",
        "2026-12-24T09-00-00",
        CODEX_ROTATE_UUID,
    );
    let codex_rotated_zst =
        codex_archived_zst_path(&env_killed.home, "2026-12-24T09-00-00", CODEX_ROTATE_UUID);
    let codex_static_zst =
        codex_archived_zst_path(&env_killed.home, "2026-12-24T08-00-00", CODEX_ZST_UUID);
    let codex_t3_path = codex_session_path(
        &env_killed.home,
        "2026/12/24",
        "2026-12-24T10-00-00",
        CODEX_T3_UUID,
    );
    let agy_path = agy_log_path(&env_killed.home, AGY_CONV_ID);

    // Prepare T3 database for the T3-managed Codex session.
    let t3_db = init_t3_db(&env_killed.home);
    insert_t3_project(&t3_db, "proj-beta", &beta_cwd);
    insert_t3_thread(
        &t3_db,
        "thr-beta-1",
        "proj-beta",
        "Beta Thread",
        "run-1",
        "{}",
    );
    insert_t3_provider_thread(&t3_db, "run-1", "thr-beta-1", "codex", CODEX_T3_UUID);
    let t3_rule_ts = offset_utc_rfc3339(-120);
    insert_t3_message(
        &t3_db,
        "t3-msg-1",
        "thr-beta-1",
        &t3_rule_ts,
        "user",
        "web",
        VERBATIM_RULE_T3,
    );

    // Seed initial large chunk across all three vendors (including .zst archive & subagent).
    let mut expected = ExpectedIngest::default();
    let claude_sub_sess_id = format!("{CLAUDE_MAIN_SESS}:agent-worker1");

    append_claude_chunk(
        &claude_main_path,
        &alpha_cwd,
        CLAUDE_MAIN_SESS,
        0,
        pairs_per_chunk,
    );
    expected.record_events(
        "claude_code",
        CLAUDE_MAIN_SESS,
        "claude_main",
        pairs_per_chunk * 2,
        pairs_per_chunk * 2,
        Some("Claude gate1 prompt #0000:".to_string()),
    );
    append_lines(
        &claude_sub_path,
        &claude_user_line_at(
            &alpha_cwd,
            CLAUDE_MAIN_SESS,
            "sub-u-1",
            &offset_utc_rfc3339(-300),
            true,
            "Subagent task prompt must not become human author.",
        ),
    );
    expected.record_events(
        "claude_code",
        &claude_sub_sess_id,
        "claude_subagent",
        1,
        1,
        Some("Subagent task prompt must not become human author.".to_string()),
    );

    let mut codex_rotate_buf = codex_session_meta_line(
        CODEX_ROTATE_UUID,
        &alpha_cwd,
        "Codex Desktop",
        "user",
        &offset_utc_rfc3339(-3_500),
    );
    codex_rotate_buf.push_str(&build_codex_lines(0, pairs_per_chunk, "rot"));
    append_lines(&codex_active_path, &codex_rotate_buf);
    expected.record_events(
        "codex",
        CODEX_ROTATE_UUID,
        "codex_rotated_zst",
        pairs_per_chunk * 2,
        pairs_per_chunk * 2,
        Some("Codex rot user turn #0000:".to_string()),
    );

    let mut codex_zst_buf = codex_session_meta_line(
        CODEX_ZST_UUID,
        &beta_cwd,
        "Codex Desktop",
        "user",
        &offset_utc_rfc3339(-3_400),
    );
    codex_zst_buf.push_str(&build_codex_lines(0, pairs_per_chunk, "arc"));
    write_zst_file(&codex_static_zst, codex_zst_buf.as_bytes());
    expected.record_events(
        "codex",
        CODEX_ZST_UUID,
        "codex_static_zst",
        pairs_per_chunk * 2,
        pairs_per_chunk * 2,
        Some("Codex arc user turn #0000:".to_string()),
    );

    let mut codex_t3_buf = codex_session_meta_line(
        CODEX_T3_UUID,
        &beta_cwd,
        "T3 Code",
        "user",
        &offset_utc_rfc3339(-200),
    );
    codex_t3_buf.push_str(&codex_user_line(1, "t3-u-1", &t3_rule_ts, VERBATIM_RULE_T3));
    append_lines(&codex_t3_path, &codex_t3_buf);
    expected.record_events(
        "codex",
        CODEX_T3_UUID,
        "codex_t3",
        1,
        1,
        Some(VERBATIM_RULE_T3.to_string()),
    );

    append_agy_chunk(&agy_path, 1, i64::try_from(pairs_per_chunk).unwrap());
    expected.record_events(
        "antigravity",
        AGY_CONV_ID,
        "antigravity",
        pairs_per_chunk * 2,
        pairs_per_chunk * 2,
        Some("Antigravity gate1 turn #0001:".to_string()),
    );

    let mut daemon = env_killed.spawn_daemon(false, None);
    let human = env_killed.human();
    wait_daemon_ready(&human).await;
    wait_index_ready(&human).await;

    // Submit the memories while transcripts are actively being written and collected.
    submit_gate1_memories(&env_killed, &alpha_cwd, &beta_cwd).await;

    let mut claude_next = pairs_per_chunk;
    let mut codex_rot_next = pairs_per_chunk;
    let mut agy_next_step = i64::try_from(pairs_per_chunk * 2 + 1).unwrap();
    let mut rotated = false;
    let mut forked = false;
    let mut wrote_claude_rule = false;

    let mut mid_flight_kills = 0usize;
    let mut incomplete_restarts = 0usize;

    for round in 0..rounds {
        // Append fresh transcript chunks before triggering scan + SIGKILL.
        append_claude_chunk(
            &claude_main_path,
            &alpha_cwd,
            CLAUDE_MAIN_SESS,
            claude_next,
            pairs_per_chunk,
        );
        expected.record_events(
            "claude_code",
            CLAUDE_MAIN_SESS,
            "claude_main",
            pairs_per_chunk * 2,
            pairs_per_chunk * 2,
            (round + 1 == rounds).then(|| {
                format!(
                    "Claude gate1 prompt #{:04}:",
                    claude_next + pairs_per_chunk - 1
                )
            }),
        );
        claude_next += pairs_per_chunk;

        if !wrote_claude_rule && round == rounds / 2 {
            let rule_ts = offset_utc_rfc3339(-60);
            append_lines(
                &claude_main_path,
                &claude_user_line_at(
                    &alpha_cwd,
                    CLAUDE_MAIN_SESS,
                    "cl-rule-1",
                    &rule_ts,
                    true,
                    VERBATIM_RULE_CLAUDE,
                ),
            );
            expected.record_events(
                "claude_code",
                CLAUDE_MAIN_SESS,
                "claude_main",
                1,
                1,
                Some(VERBATIM_RULE_CLAUDE.to_string()),
            );
            wrote_claude_rule = true;
        }

        if !rotated {
            let chunk = build_codex_lines(codex_rot_next, pairs_per_chunk, "rot");
            codex_rot_next += pairs_per_chunk;
            codex_rotate_buf.push_str(&chunk);
            append_lines(&codex_active_path, &chunk);
            expected.record_events(
                "codex",
                CODEX_ROTATE_UUID,
                "codex_rotated_zst",
                pairs_per_chunk * 2,
                pairs_per_chunk * 2,
                None,
            );
        }

        append_agy_chunk(
            &agy_path,
            agy_next_step,
            i64::try_from(pairs_per_chunk).unwrap(),
        );
        expected.record_events(
            "antigravity",
            AGY_CONV_ID,
            "antigravity",
            pairs_per_chunk * 2,
            pairs_per_chunk * 2,
            None,
        );
        agy_next_step += i64::try_from(pairs_per_chunk * 2).unwrap();

        // Trigger a scan concurrently and SIGKILL the daemon after a seeded delay.
        let scan_client = env_killed.human();
        let scan_task = tokio::spawn(async move { scan_client.scan().await });

        // Use very short delays on early rounds so we reliably catch ingestion/verification mid-flight.
        let delay_ms = if round < 3 {
            rng.gen_range_u64(1, 25)
        } else {
            rng.gen_range_u64(5, 65)
        };
        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        daemon.send_signal(libc::SIGKILL);
        let _ = daemon.wait_exit(Duration::from_secs(5));

        if scan_task.await.unwrap().is_err() {
            mid_flight_kills += 1;
        }

        // Mid-run lifecycle events: fork Claude session and rotate+compress Codex session.
        if !forked && round == 1 {
            let main_content = fs::read_to_string(&claude_main_path).unwrap();
            let mut fork_content = claude_fork_header_line(CLAUDE_MAIN_SESS);
            let mut shared_copied = 0usize;
            for line in main_content.lines().take(20) {
                // Keep original uuids (shared messages), update sessionId to the forked session.
                let mut val: serde_json::Value = serde_json::from_str(line).unwrap();
                if val.get("sessionId").is_some() {
                    val["sessionId"] = serde_json::Value::String(CLAUDE_FORK_SESS.to_string());
                }
                fork_content.push_str(&val.to_string());
                fork_content.push('\n');
                shared_copied += 1;
            }
            fork_content.push_str(&claude_user_line_at(
                &alpha_cwd,
                CLAUDE_FORK_SESS,
                "fork-unique-u-1",
                &offset_utc_rfc3339(-90),
                true,
                "Fork-only follow-up prompt after branching.",
            ));
            append_lines(&claude_fork_path, &fork_content);
            expected.fork_shared_events = shared_copied;
            expected.record_events(
                "claude_code",
                CLAUDE_FORK_SESS,
                "claude_fork",
                shared_copied + 1,
                1,
                Some("Fork-only follow-up prompt after branching.".to_string()),
            );
            forked = true;
        }

        if !rotated && round == 2 {
            // Rotate Codex active .jsonl into archived_sessions/*.jsonl.zst and remove original.
            let extra_start = codex_rot_next;
            let extra_pairs = pairs_per_chunk / 2;
            let extra = build_codex_lines(extra_start, extra_pairs, "rot");
            codex_rot_next += extra_pairs;
            codex_rotate_buf.push_str(&extra);
            write_zst_file(&codex_rotated_zst, codex_rotate_buf.as_bytes());
            fs::remove_file(&codex_active_path).unwrap();
            expected.record_events(
                "codex",
                CODEX_ROTATE_UUID,
                "codex_rotated_zst",
                extra_pairs * 2,
                extra_pairs * 2,
                Some(format!("Codex rot user turn #{extra_start:04}:")),
            );
            rotated = true;
        }

        // Restart daemon and observe whether it had unfinished work before our kill.
        daemon = env_killed.spawn_daemon(false, None);
        wait_daemon_ready(&human).await;
        wait_index_ready(&human).await;
        let st_after_restart = human.status().await.unwrap();
        let expected_at_least = claude_next * 2 + codex_rot_next * 2;
        if st_after_restart.store.events < expected_at_least
            || st_after_restart.store.verified_seq < st_after_restart.store.latest_seq
        {
            incomplete_restarts += 1;
        }
    }

    // Also add a RUNNING tail line to Antigravity, scan, then settle it with a trailing DONE line.
    append_lines(
        &agy_path,
        &agy_model_line(
            agy_next_step,
            &offset_utc_rfc3339(-30),
            "RUNNING",
            "Antigravity streaming reply that settles next.",
            None,
        ),
    );
    let _ = human.scan().await.unwrap();
    append_lines(
        &agy_path,
        &agy_model_line(
            agy_next_step + 1,
            &offset_utc_rfc3339(-20),
            "DONE",
            "Antigravity final settled reply.",
            None,
        ),
    );
    expected.record_events(
        "antigravity",
        AGY_CONV_ID,
        "antigravity",
        1,
        1,
        Some("Antigravity streaming reply that settles next.".to_string()),
    );
    expected.record_events(
        "antigravity",
        AGY_CONV_ID,
        "antigravity",
        1,
        1,
        Some("Antigravity final settled reply.".to_string()),
    );

    // Ensure multiple SIGKILLs genuinely interrupted mid-flight ingestion/verification.
    assert!(
        mid_flight_kills >= 2 && incomplete_restarts >= 2,
        "expected >= 2 mid-flight kills and >= 2 incomplete restarts \
         (mid_flight_kills={mid_flight_kills}, incomplete_restarts={incomplete_restarts})"
    );

    // Let the killed-and-restarted daemon finish all remaining ingestion and verification.
    let final_scan = human.scan().await.unwrap();
    assert_eq!(final_scan.source_errors, Vec::new());
    let killed_snapshot = snapshot_via_public_api(&human).await;

    // Independently verify every generated source, archive, fork, and subagent BEFORE comparing
    // against the uninterrupted store, so a silently dropped source cannot pass by matching zero==zero.
    assert_snapshot_matches_expected_ingest(&killed_snapshot, &expected);

    // Sanity check: both valid verbatim rules promoted automatically; short quote stayed pending.
    assert_eq!(killed_snapshot.active_memories, 2);
    assert_eq!(killed_snapshot.pending_reviews, 1);

    let _ = human.shutdown().await.unwrap();
    assert!(daemon.wait_exit(Duration::from_secs(10)).success());

    // Build an uninterrupted clean reference store from the exact final vendor logs.
    let env_clean = TestEnv::new("sbg1c");
    for subdir in [".claude", ".codex", ".gemini", ".t3"] {
        copy_dir_recursive(&env_killed.home.join(subdir), &env_clean.home.join(subdir));
    }

    let mut clean_daemon = env_clean.spawn_daemon(false, None);
    let clean_human = env_clean.human();
    wait_daemon_ready(&clean_human).await;
    wait_index_ready(&clean_human).await;

    let clean_scan = clean_human.scan().await.unwrap();
    assert_eq!(clean_scan.source_errors, Vec::new());
    submit_gate1_memories(&env_clean, &alpha_cwd, &beta_cwd).await;
    let clean_scan2 = clean_human.scan().await.unwrap();
    assert_eq!(clean_scan2.source_errors, Vec::new());

    let clean_snapshot = snapshot_via_public_api(&clean_human).await;

    let _ = clean_human.shutdown().await.unwrap();
    assert!(clean_daemon.wait_exit(Duration::from_secs(10)).success());

    // Compare every observable entity field-by-field.
    assert_eq!(killed_snapshot.sessions, clean_snapshot.sessions);
    assert_eq!(killed_snapshot.events, clean_snapshot.events);
    assert_eq!(
        killed_snapshot.active_memories,
        clean_snapshot.active_memories
    );
    assert_eq!(
        killed_snapshot.pending_reviews,
        clean_snapshot.pending_reviews
    );
    assert_eq!(killed_snapshot.issues, clean_snapshot.issues);
    assert_eq!(killed_snapshot.projects, clean_snapshot.projects);
    assert_eq!(killed_snapshot.memories, clean_snapshot.memories);
    assert_eq!(
        killed_snapshot.review_titles_and_states,
        clean_snapshot.review_titles_and_states
    );
    assert_eq!(killed_snapshot.transcripts, clean_snapshot.transcripts);
}

#[tokio::test]
async fn gate1_ingest_recovery_matches_uninterrupted_store() {
    run_gate1(0x5117_BED1_0001, 6, 110).await;
}

#[tokio::test]
#[ignore = "heavier randomized SIGKILL stress variant (§3.16)"]
async fn gate1_ingest_recovery_heavy() {
    run_gate1(0x5117_BED1_9999, 14, 140).await;
}
