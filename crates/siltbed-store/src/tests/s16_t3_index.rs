#![allow(clippy::too_many_lines)]

//! §16 tests: excluding T3 Code-added wrappers from FTS index, vector chunks, egress chunks,
//! ranked coverage/snippet picking, latest enumeration, `INDEX_RENDER_VERSION` rebuild, and
//! selective vector-store render-version upgrade.

use rusqlite::params;
use siltbed_core::api::human::HumanEmbeddingConsentSetRequest;
use siltbed_core::hash::sha256;
use siltbed_core::ids::{EventId, ProjectId};
use siltbed_core::ingest::ToolAction;
use siltbed_core::model::{AuthorKind, QuotedSpan, TranscriptRole};
use siltbed_core::paths::SiltbedPaths;
use siltbed_core::recall::{MAX_SNIPPET_CHARS, RecallLayer};

use super::m2a_ingest::{make_cursor, make_event, make_session, unwrap_resolved};
use super::m2b_index::normalized_index_rows;
use super::{approve_head, base_project_req, unwrap_written};
use crate::{
    EgressDecision, EntityVectors, INDEX_RENDER_VERSION, IndexMismatchReason, IndexOpenOutcome,
    IndexStore, IngestBatch, IngestOutcome, PartVector, ProjectIdentity, RecallHitItem,
    RecallOutcome, RecallRequest, RecallResult, SemanticRecallInput, StoreError, TruthStore,
    VECTOR_STORE_VERSION, VectorEntity, VectorStore, check_entity_egress_in_truth, recall,
    recall_with_semantic,
};

const SPEC_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const DIMS: usize = 4;

type VectorRow = (String, String, String, i64, Vec<u8>, Vec<u8>);
type PendingRow = (String, String, i64, i64);
type UpgradeSnapshot = (Vec<VectorRow>, Vec<PendingRow>, i64);

fn char_span(raw: &str, sub: &str) -> QuotedSpan {
    let byte_start = raw.find(sub).expect("substring must exist");
    let char_start = raw[..byte_start].chars().count();
    let char_end = char_start + sub.chars().count();
    QuotedSpan::new(char_start, char_end)
}

fn create_proj(truth: &mut TruthStore, cwd: &str, now_ms: i64) -> ProjectId {
    unwrap_resolved(
        truth
            .ensure_project(
                &ProjectIdentity {
                    cwd: Some(cwd.into()),
                    ..ProjectIdentity::default()
                },
                now_ms,
            )
            .unwrap(),
    )
    .project_id
}

#[allow(clippy::too_many_arguments)]
fn ingest_custom_event(
    truth: &mut TruthStore,
    project_id: &ProjectId,
    session_id: &str,
    locator: &str,
    dedupe_key: &str,
    role: TranscriptRole,
    author_kind: AuthorKind,
    author_basis: &str,
    text: &str,
    quoted_spans: Vec<QuotedSpan>,
    t3_quoted_spans: Vec<QuotedSpan>,
    actions: Vec<ToolAction>,
    occurred_at: i64,
    now_ms: i64,
) -> EventId {
    let mut ev = make_event("claude_code", session_id, dedupe_key, 0, text);
    ev.role = role;
    ev.author_kind = author_kind;
    ev.author_basis = author_basis.to_string();
    ev.quoted_spans = quoted_spans;
    ev.t3_quoted_spans = t3_quoted_spans;
    ev.actions = actions;
    ev.occurred_at = Some(occurred_at);

    let mut sess = make_session(session_id);
    sess.project_id = Some(project_id.clone());
    sess.cwd = Some("/repo/s16".into());

    let batch = IngestBatch {
        provider: "claude_code".into(),
        locator: locator.into(),
        fingerprint: Some("0123456789abcdef".into()),
        expected_cursor: None,
        next_cursor: make_cursor(10),
        parser_version: 1,
        author_rule_version: 1,
        file: None,
        reread: false,
        sessions: vec![sess],
        events: vec![ev],
        issues: vec![],
    };
    let IngestOutcome::Applied(rep) = truth.ingest_batch(&batch, now_ms).unwrap() else {
        panic!("expected applied ingest for {dedupe_key}");
    };
    rep.affected_event_ids[0].clone()
}

fn run_recall(truth: &TruthStore, index: &IndexStore, queries: &[&str]) -> RecallResult {
    let req = RecallRequest {
        queries: queries.iter().map(|s| (*s).to_string()).collect(),
        layer: RecallLayer::All,
        limit: 20,
        ..RecallRequest::default()
    };
    match recall(truth, index, &req, 50_000).unwrap() {
        RecallOutcome::Ok(res) => res,
        RecallOutcome::InvalidRequest(r) => panic!("unexpected InvalidRequest: {r:?}"),
    }
}

fn assert_snippet_matches_raw_without_t3(
    raw: &str,
    snippet: &siltbed_core::recall::Snippet,
    forbidden_substrings: &[&str],
) {
    let raw_chars: Vec<char> = raw.chars().collect();
    assert!(
        snippet.char_start <= snippet.char_end && snippet.char_end <= raw_chars.len(),
        "invalid snippet char range: {snippet:?} vs total {}",
        raw_chars.len()
    );
    let exact: String = raw_chars[snippet.char_start..snippet.char_end]
        .iter()
        .collect();
    assert_eq!(snippet.text, exact, "snippet offsets must match raw text");
    for bad in forbidden_substrings {
        assert!(
            !snippet.text.contains(bad),
            "snippet leaked T3 substring {bad:?}: {:?}",
            snippet.text
        );
    }
}

fn unit_vec(raw: [f32; DIMS]) -> Vec<f32> {
    let norm = raw
        .iter()
        .map(|&v| f64::from(v) * f64::from(v))
        .sum::<f64>()
        .sqrt();
    raw.into_iter()
        .map(|v| {
            #[allow(clippy::cast_possible_truncation)]
            {
                (f64::from(v) / norm) as f32
            }
        })
        .collect()
}

#[test]
fn s16_search_excludes_t3_spans_keeps_user_pasted_command_tool_and_all_roles() {
    let mut truth = TruthStore::open_in_memory().unwrap();
    let pid = create_proj(&mut truth, "/repo/s16-search", 1_000);

    // 1. Multi-segment message with explicit `t3_quoted_spans`, pasted overlap, non-T3 tool, and command.
    let t3_head = "<t3_code_instructions>T3ONLYHEAD 专有说明头</t3_code_instructions>\n";
    let user_1 = "第一段用户原话 ALPHA_USER";
    let t3_mid = "\n<t3_wrapper>T3ONLYMID 中间包装</t3_wrapper>\n";
    let pasted_overlap =
        "<pasted_content id=\"1\">PASTED_OVERLAP_TOKEN 粘贴重叠日志</pasted_content>";
    let t3_mid2 = "\n<t3_wrapper>T3ONLYMID2 二段包装</t3_wrapper>\n";
    let user_2 = "第二段用户原话 BETA_USER";
    let tool = "\n<system-reminder>TOOL_KEEP_TOKEN 工具保留提示</system-reminder>";
    let cmd = "\n<command-name>/deploy</command-name><command-args>staging_env</command-args>";
    let t3_tail = "\n<runtime_info>T3ONLYTAIL</runtime_info>";
    let raw_multi =
        format!("{t3_head}{user_1}{t3_mid}{pasted_overlap}{t3_mid2}{user_2}{tool}{cmd}{t3_tail}");
    let sp_t3_head = char_span(&raw_multi, t3_head);
    // Cover t3_mid + pasted_overlap + t3_mid2 in ONE T3 span; pasted_overlap in quoted_spans must survive!
    let sp_pasted = char_span(&raw_multi, pasted_overlap);
    let sp_t3_middle_all = QuotedSpan::new(
        char_span(&raw_multi, t3_mid).char_start,
        char_span(&raw_multi, t3_mid2).char_end,
    );
    let sp_tool = char_span(&raw_multi, tool);
    let sp_cmd = char_span(&raw_multi, cmd);
    let sp_t3_tail = char_span(&raw_multi, t3_tail);
    let ev_multi = ingest_custom_event(
        &mut truth,
        &pid,
        "s-multi",
        "/logs/s-multi.jsonl",
        "dk-multi",
        TranscriptRole::User,
        AuthorKind::Human,
        "t3_user_web",
        &raw_multi,
        vec![sp_pasted, sp_tool, sp_cmd],
        vec![sp_t3_head, sp_t3_middle_all, sp_t3_tail],
        vec![],
        2_000,
        2_000,
    );

    // 2. Fallback `<t3_code_instructions>` with empty spans (assistant/agent role too -> all roles/authors treated equally).
    let raw_fallback = "  <t3_code_instructions>FALLBACK_T3_SECRET 说明正文</t3_code_instructions>\n\n<user_request>\n回退识别后的正文 GAMMA_FALLBACK\n</user_request><runtime_info>FALLBACK_TAIL_SECRET</runtime_info>";
    let ev_fallback = ingest_custom_event(
        &mut truth,
        &pid,
        "s-fallback",
        "/logs/s-fallback.jsonl",
        "dk-fallback",
        TranscriptRole::Assistant,
        AuthorKind::Agent,
        "direct",
        raw_fallback,
        vec![],
        vec![],
        vec![],
        2_100,
        2_100,
    );

    // 3. System/harness message with explicit T3 spans -> also stripped.
    let raw_sys =
        "<t3_code_instructions>SYST3_HIDDEN</t3_code_instructions>\n系统保留正文 DELTA_SYS";
    let sp_sys_t3 = char_span(
        raw_sys,
        "<t3_code_instructions>SYST3_HIDDEN</t3_code_instructions>\n",
    );
    let ev_sys = ingest_custom_event(
        &mut truth,
        &pid,
        "s-sys",
        "/logs/s-sys.jsonl",
        "dk-sys",
        TranscriptRole::System,
        AuthorKind::Harness,
        "t3_notification",
        raw_sys,
        vec![],
        vec![sp_sys_t3],
        vec![],
        2_200,
        2_200,
    );

    // 4. All-T3 message -> must produce 0 index rows and not be searchable.
    let raw_all_t3 = "<t3_code_instructions>PURE_T3_ONLY_DOC</t3_code_instructions>\n<user_request>   </user_request>";
    let ev_all_t3 = ingest_custom_event(
        &mut truth,
        &pid,
        "s-allt3",
        "/logs/s-allt3.jsonl",
        "dk-allt3",
        TranscriptRole::User,
        AuthorKind::Unknown,
        "direct",
        raw_all_t3,
        vec![],
        vec![],
        vec![],
        2_300,
        2_300,
    );

    // 5. Blank-body event with tool actions summary -> unaffected.
    let ev_actions = ingest_custom_event(
        &mut truth,
        &pid,
        "s-act",
        "/logs/s-act.jsonl",
        "dk-act",
        TranscriptRole::Assistant,
        AuthorKind::Agent,
        "direct",
        "   \n\t ",
        vec![],
        vec![],
        vec![ToolAction {
            kind: "command".into(),
            tool: "shell".into(),
            target: "ACTIONS_SUMMARY_TOKEN".into(),
            ok: Some(true),
        }],
        2_400,
        2_400,
    );

    let mut idx = IndexStore::open_in_memory(&truth.identity().unwrap()).unwrap();
    idx.catch_up(&truth).unwrap();

    // All-T3 event must have 0 docs in index.db.
    let all_t3_docs: i64 = idx
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM docs WHERE entity = 'event' AND entity_id = ?1",
            [ev_all_t3.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(all_t3_docs, 0, "all-T3 event must not enter index");

    // Searching T3-only terms must return 0 hits.
    for t3_term in [
        "T3ONLYHEAD",
        "专有说明头",
        "T3ONLYMID",
        "T3ONLYMID2",
        "T3ONLYTAIL",
        "FALLBACK_T3_SECRET",
        "FALLBACK_TAIL_SECRET",
        "SYST3_HIDDEN",
        "PURE_T3_ONLY_DOC",
    ] {
        let res = run_recall(&truth, &idx, &[t3_term]);
        assert!(
            res.hits.is_empty(),
            "T3-only term {t3_term:?} must not match, got {} hits",
            res.hits.len()
        );
    }

    let forbidden = [
        "T3ONLYHEAD",
        "T3ONLYMID",
        "T3ONLYMID2",
        "T3ONLYTAIL",
        "FALLBACK_T3_SECRET",
        "FALLBACK_TAIL_SECRET",
        "SYST3_HIDDEN",
        "<t3_code_instructions>",
        "</t3_code_instructions>",
    ];

    // User words (both segments), pasted overlap, tool, slash command must all match `ev_multi`.
    for keep_term in [
        "ALPHA_USER",
        "BETA_USER",
        "PASTED_OVERLAP_TOKEN",
        "粘贴重叠日志",
        "TOOL_KEEP_TOKEN",
        "staging_env",
    ] {
        let res = run_recall(&truth, &idx, &[keep_term]);
        assert_eq!(res.hits.len(), 1, "expected 1 hit for {keep_term:?}");
        let RecallHitItem::Event(hit) = &res.hits[0].item else {
            panic!("expected event hit");
        };
        assert_eq!(hit.event_id, ev_multi);
        assert_snippet_matches_raw_without_t3(&raw_multi, &hit.snippet, &forbidden);
    }

    // Fallback assistant event, system/harness event, and actions-summary event all match cleanly.
    let res_fb = run_recall(&truth, &idx, &["GAMMA_FALLBACK"]);
    assert_eq!(res_fb.hits.len(), 1);
    let RecallHitItem::Event(hit_fb) = &res_fb.hits[0].item else {
        panic!("expected event hit");
    };
    assert_eq!(hit_fb.event_id, ev_fallback);
    assert_snippet_matches_raw_without_t3(raw_fallback, &hit_fb.snippet, &forbidden);

    let res_sys = run_recall(&truth, &idx, &["DELTA_SYS"]);
    assert_eq!(res_sys.hits.len(), 1);
    let RecallHitItem::Event(hit_sys) = &res_sys.hits[0].item else {
        panic!("expected event hit");
    };
    assert_eq!(hit_sys.event_id, ev_sys);
    assert_snippet_matches_raw_without_t3(raw_sys, &hit_sys.snippet, &forbidden);

    let res_act = run_recall(&truth, &idx, &["ACTIONS_SUMMARY_TOKEN"]);
    assert_eq!(res_act.hits.len(), 1);
    let RecallHitItem::Event(hit_act) = &res_act.hits[0].item else {
        panic!("expected event hit");
    };
    assert_eq!(hit_act.event_id, ev_actions);
}

#[test]
fn s16_cross_boundary_tokens_without_separator_match_index_coverage_and_snippet() {
    let mut truth = TruthStore::open_in_memory().unwrap();
    let pid = create_proj(&mut truth, "/repo/s16-boundary", 1_000);

    // 1. English + long middle + English touching T3 on BOTH ends with NO space/punctuation.
    //    `omegaend` sits near the end of a 900-char chunk (> MAX_SNIPPET_CHARS), so `best_place`
    //    in ranked.rs MUST tokenize it identically and center the snippet around it.
    let pad = "filler ".repeat(110); // ~770 chars
    let raw_en = format!("T3WORDalpha {pad}omegaendT3TAIL");
    let sp_en_l = QuotedSpan::new(0, "T3WORD".chars().count());
    let sp_en_r = QuotedSpan::new(
        raw_en.chars().count() - "T3TAIL".chars().count(),
        raw_en.chars().count(),
    );
    let ev_en = ingest_custom_event(
        &mut truth,
        &pid,
        "s-en",
        "/logs/s-en.jsonl",
        "dk-en",
        TranscriptRole::User,
        AuthorKind::Human,
        "t3_user_web",
        &raw_en,
        vec![],
        vec![sp_en_l, sp_en_r],
        vec![],
        3_000,
        3_000,
    );

    // 2. CJK directly touching T3 on both sides with NO space/punctuation.
    let raw_zh = "说明死锁检测尾注";
    let sp_zh_l = QuotedSpan::new(0, 2); // "说明"
    let sp_zh_r = QuotedSpan::new(6, 8); // "尾注"
    let ev_zh = ingest_custom_event(
        &mut truth,
        &pid,
        "s-zh",
        "/logs/s-zh.jsonl",
        "dk-zh",
        TranscriptRole::User,
        AuthorKind::Human,
        "t3_user_web",
        raw_zh,
        vec![],
        vec![sp_zh_l, sp_zh_r],
        vec![],
        3_100,
        3_100,
    );

    // 3. Identifiers, CamelCase, and versions directly touching T3 with NO space/punctuation.
    let raw_id = "t3xfoo_bar p3.51.3 4.20.1z q9CamelCase";
    let sp_id_1 = QuotedSpan::new(0, 3); // "t3x" touching "foo_bar"
    let sp_id_2 = {
        let s = char_span(raw_id, "p3.51.3");
        QuotedSpan::new(s.char_start, s.char_start + 1) // "p" touching "3.51.3"
    };
    let sp_id_3 = {
        let s = char_span(raw_id, "4.20.1z");
        QuotedSpan::new(s.char_end - 1, s.char_end) // "z" touching "4.20.1"
    };
    let sp_id_4 = {
        let s = char_span(raw_id, "q9CamelCase");
        QuotedSpan::new(s.char_start, s.char_start + 2) // "q9" touching "CamelCase"
    };
    let ev_id = ingest_custom_event(
        &mut truth,
        &pid,
        "s-id",
        "/logs/s-id.jsonl",
        "dk-id",
        TranscriptRole::User,
        AuthorKind::Human,
        "t3_user_web",
        raw_id,
        vec![],
        vec![sp_id_1, sp_id_2, sp_id_3, sp_id_4],
        vec![],
        3_200,
        3_200,
    );

    let mut idx = IndexStore::open_in_memory(&truth.identity().unwrap()).unwrap();
    idx.catch_up(&truth).unwrap();

    // English boundary hits + snippet centering on `omegaend` (must NOT contain T3WORD or T3TAIL).
    for (q, expected_word) in [("alpha", "alpha"), ("omegaend", "omegaend")] {
        let res = run_recall(&truth, &idx, &[q]);
        assert_eq!(res.hits.len(), 1, "query {q:?} must hit");
        assert!(
            (res.hits[0].coverage - 1.0).abs() < 1e-9,
            "coverage for {q:?}"
        );
        let RecallHitItem::Event(hit) = &res.hits[0].item else {
            panic!("expected event hit");
        };
        assert_eq!(hit.event_id, ev_en);
        assert!(
            hit.snippet.text.contains(expected_word),
            "snippet for {q:?} must center on {expected_word:?}, got {:?}",
            hit.snippet.text
        );
        assert_snippet_matches_raw_without_t3(&raw_en, &hit.snippet, &["T3WORD", "T3TAIL"]);
    }
    for bad in ["T3WORDalpha", "omegaendT3TAIL", "T3WORD", "T3TAIL"] {
        assert!(
            run_recall(&truth, &idx, &[bad]).hits.is_empty(),
            "cross-boundary artifact {bad:?} must not match"
        );
    }

    // CJK boundary hits: kept bigrams hit with coverage 1.0; cross-boundary bigrams do NOT hit.
    let res_zh = run_recall(&truth, &idx, &["死锁检测"]);
    assert_eq!(res_zh.hits.len(), 1);
    assert!((res_zh.hits[0].coverage - 1.0).abs() < 1e-9);
    let RecallHitItem::Event(hit_zh) = &res_zh.hits[0].item else {
        panic!("expected event hit");
    };
    assert_eq!(hit_zh.event_id, ev_zh);
    assert_eq!(hit_zh.snippet.text, "死锁检测");
    assert_snippet_matches_raw_without_t3(raw_zh, &hit_zh.snippet, &["说明", "尾注"]);

    for bad_zh in ["明死", "测尾", "说明", "尾注"] {
        assert!(
            run_recall(&truth, &idx, &[bad_zh]).hits.is_empty(),
            "cross-boundary CJK {bad_zh:?} must not match"
        );
    }

    // Identifier, CamelCase & version boundary hits.
    for (q, expected_sub) in [
        ("foo_bar", "foo_bar"),
        ("3.51.3", "3.51.3"),
        ("4.20.1", "4.20.1"),
        ("CamelCase", "CamelCase"),
    ] {
        let res = run_recall(&truth, &idx, &[q]);
        assert_eq!(res.hits.len(), 1, "identifier/version {q:?} must hit");
        assert!(
            (res.hits[0].coverage - 1.0).abs() < 1e-9,
            "coverage for {q:?}"
        );
        let RecallHitItem::Event(hit) = &res.hits[0].item else {
            panic!("expected event hit");
        };
        assert_eq!(hit.event_id, ev_id);
        assert!(hit.snippet.text.contains(expected_sub));
        assert_snippet_matches_raw_without_t3(
            raw_id,
            &hit.snippet,
            &["t3x", "p3.51.3", "4.20.1z", "q9"],
        );
    }
    for bad_only in ["t3x", "q9", "p3.51.3", "4.20.1z"] {
        assert!(
            run_recall(&truth, &idx, &[bad_only]).hits.is_empty(),
            "T3-only/cross-boundary ident {bad_only:?} must not match"
        );
    }
    // Directly verify zero cross-boundary tokens exist in `docs_fts` (stronger than recall
    // coverage threshold, since CamelCase/snake_case queries also match kept sub-parts).
    for fts_expr in [
        r#"ident:"t3wordalpha""#,
        r#"ident:"omegaendt3tail""#,
        r#"ident:"t3xfoo_bar""#,
        r#"ident:"t3xfoo""#,
        r#"ident:"p3.51.3""#,
        r#"ident:"4.20.1z""#,
        r#"ident:"q9camelcase""#,
        r#"ident:"q9""#,
        r#"bi:"明死""#,
        r#"bi:"测尾""#,
    ] {
        let count: i64 = idx
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM docs_fts WHERE docs_fts MATCH ?1",
                [fts_expr],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            count, 0,
            "cross-boundary FTS term {fts_expr} must not exist"
        );
    }
}

#[test]
fn s16_enumerate_latest_starts_at_first_kept_segment_without_crossing_t3() {
    let mut truth = TruthStore::open_in_memory().unwrap();
    let pid = create_proj(&mut truth, "/repo/s16-latest", 1_000);

    // 1. Explicit T3 prefix + short kept segment + T3 middle + second kept segment.
    let raw_multi = "<t3_head>前置说明</t3_head>第一段用户<t3_mid>中间说明</t3_mid>第二段用户";
    let sp_h = char_span(raw_multi, "<t3_head>前置说明</t3_head>");
    let sp_m = char_span(raw_multi, "<t3_mid>中间说明</t3_mid>");
    let ev_multi = ingest_custom_event(
        &mut truth,
        &pid,
        "s1",
        "/logs/s1.jsonl",
        "dk-1",
        TranscriptRole::User,
        AuthorKind::Human,
        "t3_user_web",
        raw_multi,
        vec![],
        vec![sp_h, sp_m],
        vec![],
        4_000,
        4_000,
    );

    // 2. Fallback T3 wrapper with blank gap between closing instructions and `<user_request>`.
    let raw_fb = "<t3_code_instructions>大段说明</t3_code_instructions>\n\n<user_request>\n最近列表原话\n</user_request><runtime_info>tail</runtime_info>";
    let ev_fb = ingest_custom_event(
        &mut truth,
        &pid,
        "s2",
        "/logs/s2.jsonl",
        "dk-2",
        TranscriptRole::User,
        AuthorKind::Unknown,
        "direct",
        raw_fb,
        vec![],
        vec![],
        vec![],
        4_100,
        4_100,
    );

    // 3. All-T3 event: still appears in latest list, falls back to displaying from char 0.
    let raw_all_t3 = "<t3_code_instructions>全都是说明</t3_code_instructions>";
    let ev_all = ingest_custom_event(
        &mut truth,
        &pid,
        "s3",
        "/logs/s3.jsonl",
        "dk-3",
        TranscriptRole::User,
        AuthorKind::Unknown,
        "direct",
        raw_all_t3,
        vec![],
        vec![],
        vec![],
        4_200,
        4_200,
    );

    // 4. Long kept segment (> MAX_SNIPPET_CHARS) followed by trailing T3: capped at MAX_SNIPPET_CHARS, never crosses into T3.
    let long_kept = "文".repeat(MAX_SNIPPET_CHARS + 50);
    let raw_long = format!("<t3>H</t3>{long_kept}<t3>T</t3>");
    let ev_long = ingest_custom_event(
        &mut truth,
        &pid,
        "s4",
        "/logs/s4.jsonl",
        "dk-4",
        TranscriptRole::User,
        AuthorKind::Human,
        "t3_user_web",
        &raw_long,
        vec![],
        vec![
            QuotedSpan::new(0, 10),
            QuotedSpan::new(10 + long_kept.chars().count(), raw_long.chars().count()),
        ],
        vec![],
        4_300,
        4_300,
    );

    let mut idx = IndexStore::open_in_memory(&truth.identity().unwrap()).unwrap();
    idx.catch_up(&truth).unwrap();

    // Paginate with limit = 2 to confirm listing set, order, and pagination stay intact.
    let mut collected = Vec::new();
    let mut cursor = None;
    loop {
        let req = RecallRequest {
            queries: vec![],
            layer: RecallLayer::Transcripts,
            limit: 2,
            cursor: cursor.clone(),
            ..RecallRequest::default()
        };
        let RecallOutcome::Ok(page) = recall(&truth, &idx, &req, 50_000).unwrap() else {
            panic!("expected ok");
        };
        for hit in page.hits {
            let RecallHitItem::Event(e) = hit.item else {
                panic!("expected event");
            };
            collected.push(e);
        }
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }

    let ids: Vec<EventId> = collected.iter().map(|e| e.event_id.clone()).collect();
    assert_eq!(ids, vec![ev_long, ev_all, ev_fb, ev_multi]);

    // 4 (ev_long): starts right after `<t3>H</t3>` (char 10), length == MAX_SNIPPET_CHARS, no T3.
    assert_eq!(collected[0].snippet.char_start, 10);
    assert_eq!(collected[0].snippet.char_end, 10 + MAX_SNIPPET_CHARS);
    assert_snippet_matches_raw_without_t3(&raw_long, &collected[0].snippet, &["<t3>"]);

    // 3 (ev_all): no kept segment -> falls back to showing from start (char 0).
    assert_eq!(collected[1].snippet.char_start, 0);
    assert_eq!(collected[1].snippet.text, raw_all_t3);

    // 2 (ev_fb): starts at `\n最近列表原话\n`, zero T3 tags.
    assert!(collected[2].snippet.text.contains("最近列表原话"));
    assert_snippet_matches_raw_without_t3(
        raw_fb,
        &collected[2].snippet,
        &["<t3_code_instructions>", "<user_request>", "<runtime_info>"],
    );

    // 1 (ev_multi): exact first kept segment `"第一段用户"`, stops before `<t3_mid>`.
    assert_eq!(collected[3].snippet.text, "第一段用户");
    assert_eq!(collected[3].snippet.char_start, sp_h.char_end);
    assert_eq!(collected[3].snippet.char_end, sp_m.char_start);
}

#[test]
fn s16_index_v1_reopens_with_render_version_mismatch_and_rebuilds_identically() {
    assert_eq!(INDEX_RENDER_VERSION, 2);

    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("sb"));
    let mut truth = TruthStore::open_or_init(&paths).unwrap();
    let pid = create_proj(&mut truth, "/repo/s16-rebuild", 1_000);

    let raw_t3 = "<t3_code_instructions>OLD_V1_T3_TERM</t3_code_instructions>\n<user_request>\n保留正文 KEPT_REBUILD_TERM\n</user_request>";
    let _ev_t3 = ingest_custom_event(
        &mut truth,
        &pid,
        "s-t3",
        "/logs/s-t3.jsonl",
        "dk-t3",
        TranscriptRole::User,
        AuthorKind::Unknown,
        "direct",
        raw_t3,
        vec![],
        vec![],
        vec![],
        2_000,
        2_000,
    );
    let _ev_plain = ingest_custom_event(
        &mut truth,
        &pid,
        "s-plain",
        "/logs/s-plain.jsonl",
        "dk-plain",
        TranscriptRole::User,
        AuthorKind::Human,
        "direct",
        "普通消息 PLAIN_TERM",
        vec![],
        vec![],
        vec![],
        2_100,
        2_100,
    );
    let (mid, vid, _) = unwrap_written(
        truth
            .remember(
                &base_project_req(pid.as_str(), "Mem Title", "Mem body MEM_TERM"),
                2_200,
            )
            .unwrap(),
    );
    approve_head(&mut truth, &mid, &vid, 2_250);

    // Create index.db and downgrade its render_version to 1 to simulate an existing v1 index.
    {
        let (mut idx, _) = IndexStore::open(&paths, &truth.identity().unwrap()).unwrap();
        idx.catch_up(&truth).unwrap();
        idx.connection()
            .execute(
                "UPDATE index_meta SET value = 1 WHERE key = 'render_version'",
                [],
            )
            .unwrap();
    }

    let (mut reopened, outcome) = IndexStore::open(&paths, &truth.identity().unwrap()).unwrap();
    assert_eq!(
        outcome,
        IndexOpenOutcome::Recreated {
            reason: IndexMismatchReason::RenderVersionMismatch
        }
    );
    reopened.catch_up(&truth).unwrap();

    let mut fresh = IndexStore::open_in_memory(&truth.identity().unwrap()).unwrap();
    fresh.rebuild(&truth).unwrap();
    assert_eq!(
        normalized_index_rows(&reopened),
        normalized_index_rows(&fresh)
    );
    assert_eq!(
        run_recall(&truth, &reopened, &["OLD_V1_T3_TERM"]).hits,
        Vec::new()
    );
    assert_eq!(
        run_recall(&truth, &reopened, &["KEPT_REBUILD_TERM"])
            .hits
            .len(),
        1
    );
}

#[test]
fn s16_vector_store_selective_render_upgrade_preserves_unaffected_and_is_idempotent() {
    assert_eq!(VECTOR_STORE_VERSION, 1);

    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("sb"));
    let mut truth = TruthStore::open_or_init(&paths).unwrap();
    let pid = create_proj(&mut truth, "/repo/s16-vec", 1_000);

    // Unaffected entities: memory, normal event, event mentioning `<t3_code_instructions>` in middle,
    // and pasted-only event (quoted_spans non-empty, t3_quoted_spans empty).
    let (m1, m1_vid) = {
        let (m, v, _) = unwrap_written(
            truth
                .remember(
                    &base_project_req(
                        pid.as_str(),
                        "Unaffected Mem",
                        "Memory body stays untouched",
                    ),
                    1_100,
                )
                .unwrap(),
        );
        approve_head(&mut truth, &m, &v, 1_110);
        (m, v)
    };
    let e_normal = ingest_custom_event(
        &mut truth,
        &pid,
        "s-norm",
        "/logs/s-norm.jsonl",
        "dk-norm",
        TranscriptRole::User,
        AuthorKind::Human,
        "direct",
        "普通对话向量不动 UNAFFECTED_NORMAL",
        vec![],
        vec![],
        vec![],
        1_200,
        1_200,
    );
    let e_mid_tag = ingest_custom_event(
        &mut truth,
        &pid,
        "s-mid",
        "/logs/s-mid.jsonl",
        "dk-mid",
        TranscriptRole::User,
        AuthorKind::Human,
        "direct",
        "讨论 <t3_code_instructions> 标签在中间不应重排",
        vec![],
        vec![],
        vec![],
        1_300,
        1_300,
    );
    let raw_pasted = "<pasted_content>仅粘贴不重排</pasted_content>\n用户原话";
    let e_pasted = ingest_custom_event(
        &mut truth,
        &pid,
        "s-pasted",
        "/logs/s-pasted.jsonl",
        "dk-pasted",
        TranscriptRole::User,
        AuthorKind::Human,
        "direct",
        raw_pasted,
        vec![char_span(
            raw_pasted,
            "<pasted_content>仅粘贴不重排</pasted_content>",
        )],
        vec![],
        vec![],
        1_400,
        1_400,
    );

    // Affected entities:
    // 1. Explicit `t3_quoted_spans` with long T3 header (> 1200 chars -> 2 chunks in v1, 1 chunk in v2).
    let long_t3_head = format!(
        "<t3_code_instructions>{}</t3_code_instructions>\n",
        "说".repeat(1_300)
    );
    let raw_t3_spans = format!("{long_t3_head}受影响显式区间正文 EXPLICITSPANSONLY");
    let e_t3_spans = ingest_custom_event(
        &mut truth,
        &pid,
        "s-t3s",
        "/logs/s-t3s.jsonl",
        "dk-t3s",
        TranscriptRole::User,
        AuthorKind::Human,
        "t3_user_web",
        &raw_t3_spans,
        vec![],
        vec![char_span(&raw_t3_spans, &long_t3_head)],
        vec![],
        1_500,
        1_500,
    );
    // 2. Fallback `<t3_code_instructions>` with leading whitespace.
    let raw_t3_fb = " \n\t<t3_code_instructions>回退前缀说明</t3_code_instructions>\n<user_request>\n受影响回退正文 T3_FB_BODY\n</user_request>";
    let e_t3_fb = ingest_custom_event(
        &mut truth,
        &pid,
        "s-t3fb",
        "/logs/s-t3fb.jsonl",
        "dk-t3fb",
        TranscriptRole::User,
        AuthorKind::Unknown,
        "direct",
        raw_t3_fb,
        vec![],
        vec![],
        vec![],
        1_600,
        1_600,
    );
    // 3. All-T3 event (had old v1 vector; becomes 0 chunks in v2).
    let raw_all_t3 = "<t3_code_instructions>整条都是说明</t3_code_instructions>";
    let e_all_t3 = ingest_custom_event(
        &mut truth,
        &pid,
        "s-allt3",
        "/logs/s-allt3.jsonl",
        "dk-allt3",
        TranscriptRole::User,
        AuthorKind::Unknown,
        "direct",
        raw_all_t3,
        vec![],
        vec![],
        vec![],
        1_700,
        1_700,
    );

    let mut idx = IndexStore::open(&paths, &truth.identity().unwrap())
        .unwrap()
        .0;
    idx.catch_up(&truth).unwrap();

    // Open fresh VectorStore, catch up, then simulate an old v1 DB:
    // - No `render_version` key in `meta`
    // - All entities already embedded with distinct v1 vectors (including 2 chunks for `e_t3_spans`)
    // - `pending` empty
    let identity = truth.identity().unwrap();
    let mut vs = VectorStore::open(&paths, &identity, SPEC_A, DIMS).unwrap();
    vs.catch_up(&truth, 2_000).unwrap();

    let v_keep = unit_vec([1.0, 0.0, 0.0, 0.0]);
    let v_old_t3 = unit_vec([0.0, 1.0, 0.0, 0.0]);
    let to_blob = |v: &[f32]| -> Vec<u8> { v.iter().flat_map(|x| x.to_le_bytes()).collect() };
    {
        let conn = vs.connection();
        conn.execute("DELETE FROM meta WHERE key = 'render_version'", [])
            .unwrap();
        conn.execute("DELETE FROM pending", []).unwrap();
        conn.execute("DELETE FROM vectors", []).unwrap();
        let mut ins = conn
            .prepare(
                "INSERT INTO vectors(entity, entity_id, version_id, chunk_no, part_no, text_hash, vector)
                 VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6)",
            )
            .unwrap();
        // Unaffected rows
        ins.execute(params![
            "memory",
            m1.as_str(),
            m1_vid.as_str(),
            0_i64,
            sha256(b"m1").as_slice(),
            to_blob(&v_keep).as_slice()
        ])
        .unwrap();
        for (eid, tag) in [
            (&e_normal, b"norm".as_slice()),
            (&e_mid_tag, b"mid".as_slice()),
            (&e_pasted, b"pasted".as_slice()),
        ] {
            ins.execute(params![
                "event",
                eid.as_str(),
                "",
                0_i64,
                sha256(tag).as_slice(),
                to_blob(&v_keep).as_slice()
            ])
            .unwrap();
        }
        // Affected rows (with stale v1 chunk_nos: 0 and 1 for e_t3_spans!)
        ins.execute(params![
            "event",
            e_t3_spans.as_str(),
            "",
            0_i64,
            sha256(b"old-t3-chunk0").as_slice(),
            to_blob(&v_old_t3).as_slice()
        ])
        .unwrap();
        ins.execute(params![
            "event",
            e_t3_spans.as_str(),
            "",
            1_i64,
            sha256(b"old-t3-chunk1").as_slice(),
            to_blob(&v_old_t3).as_slice()
        ])
        .unwrap();
        ins.execute(params![
            "event",
            e_t3_fb.as_str(),
            "",
            0_i64,
            sha256(b"old-fb").as_slice(),
            to_blob(&v_old_t3).as_slice()
        ])
        .unwrap();
        ins.execute(params![
            "event",
            e_all_t3.as_str(),
            "",
            0_i64,
            sha256(b"old-all").as_slice(),
            to_blob(&v_old_t3).as_slice()
        ])
        .unwrap();
    }

    let snapshot_unaffected = |store: &VectorStore| -> Vec<VectorRow> {
        let mut stmt = store
            .connection()
            .prepare(
                "SELECT entity, entity_id, version_id, chunk_no, text_hash, vector
                 FROM vectors
                 WHERE entity = 'memory' OR entity_id IN (?1, ?2, ?3)
                 ORDER BY entity, entity_id, version_id, chunk_no",
            )
            .unwrap();
        stmt.query_map(
            params![e_normal.as_str(), e_mid_tag.as_str(), e_pasted.as_str()],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .unwrap()
        .map(Result::unwrap)
        .collect()
    };
    let unaffected_before = snapshot_unaffected(&vs);
    assert_eq!(unaffected_before.len(), 4);

    // Reopen existing v1 DB without `render_version` key: must NOT discard unaffected vectors.
    drop(vs);
    let mut vs = VectorStore::open(&paths, &identity, SPEC_A, DIMS).unwrap();
    assert_eq!(snapshot_unaffected(&vs), unaffected_before);

    // Before `catch_up`, search & pending_texts must refuse stale v1 vectors (`resync_required`).
    assert!(matches!(
        vs.search(std::slice::from_ref(&v_old_t3), 0.5, None),
        Err(StoreError::VectorStore {
            reason: "resync_required"
        })
    ));
    assert!(matches!(
        vs.pending_texts(&truth, 10, 100_000),
        Err(StoreError::VectorStore {
            reason: "resync_required"
        })
    ));

    // Upgrade via catch_up: selectively drops affected vectors and re-enqueues only affected events.
    vs.catch_up(&truth, 3_000).unwrap();

    let render_ver: i64 = vs
        .connection()
        .query_row(
            "SELECT value FROM meta WHERE key = 'render_version'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(render_ver, i64::from(INDEX_RENDER_VERSION));

    // Unaffected vectors are byte-for-byte identical; affected vectors are gone.
    assert_eq!(snapshot_unaffected(&vs), unaffected_before);
    let total_vectors: i64 = vs
        .connection()
        .query_row("SELECT COUNT(*) FROM vectors", [], |r| r.get(0))
        .unwrap();
    assert_eq!(total_vectors, 4, "only unaffected vectors may remain");

    // Pending contains ONLY the 3 affected events.
    let pending_ids: Vec<(String, String)> = {
        let mut stmt = vs
            .connection()
            .prepare("SELECT entity, entity_id FROM pending ORDER BY entity, entity_id")
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    let mut expected_pending = vec![
        ("event".to_string(), e_t3_spans.as_str().to_string()),
        ("event".to_string(), e_t3_fb.as_str().to_string()),
        ("event".to_string(), e_all_t3.as_str().to_string()),
    ];
    expected_pending.sort();
    assert_eq!(pending_ids, expected_pending);

    // Before re-embedding: vector search does NOT return stale hits for affected events,
    // while semantic recall still returns `e_t3_spans` via keyword search cleanly.
    let stale_hits = vs
        .search(std::slice::from_ref(&v_old_t3), 0.5, None)
        .unwrap();
    assert!(
        stale_hits.is_empty(),
        "old T3 vectors must be absent before re-embed"
    );
    let keep_hits = vs.search(std::slice::from_ref(&v_keep), 0.5, None).unwrap();
    assert_eq!(keep_hits.len(), 4);

    let sem_req = RecallRequest {
        queries: vec!["EXPLICITSPANSONLY".into()],
        ..RecallRequest::default()
    };
    let RecallOutcome::Ok(semantic_out) = recall_with_semantic(
        &truth,
        &idx,
        &sem_req,
        50_000,
        Some(SemanticRecallInput {
            spec_id: SPEC_A,
            threshold: 0.5,
            hits: &stale_hits,
        }),
    )
    .unwrap() else {
        panic!("expected ok");
    };
    assert_eq!(semantic_out.hits.len(), 1);
    let RecallHitItem::Event(ev_hit) = &semantic_out.hits[0].item else {
        panic!("expected event");
    };
    assert_eq!(ev_hit.event_id, e_t3_spans);
    assert!(!ev_hit.snippet.text.contains("t3_code_instructions"));

    // Second `catch_up` is a strict no-op (no extra enqueues or mutations).
    let pending_before_second: Vec<(String, String, i64)> = {
        let mut stmt = vs
            .connection()
            .prepare(
                "SELECT entity, entity_id, enqueued_at FROM pending ORDER BY entity, entity_id",
            )
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    vs.catch_up(&truth, 9_000).unwrap();
    let pending_after_second: Vec<(String, String, i64)> = {
        let mut stmt = vs
            .connection()
            .prepare(
                "SELECT entity, entity_id, enqueued_at FROM pending ORDER BY entity, entity_id",
            )
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert_eq!(pending_after_second, pending_before_second);

    // Re-embed pending batch: only the 3 affected events appear, with T3 stripped (0 chunks for all-T3).
    let batch = vs.pending_texts(&truth, 10, 100_000).unwrap();
    assert_eq!(batch.len(), 3);
    let mut done = Vec::new();
    for item in batch {
        match &item.entity {
            VectorEntity::Event(id) if *id == e_all_t3 => {
                assert!(item.chunks.is_empty(), "all-T3 event must render 0 chunks");
                done.push(EntityVectors {
                    entity: item.entity,
                    texts_hash: item.texts_hash,
                    parts: vec![],
                });
            }
            VectorEntity::Event(id) if *id == e_t3_spans || *id == e_t3_fb => {
                assert_eq!(item.chunks.len(), 1);
                assert!(!item.chunks[0].text.contains("t3_code_instructions"));
                let h = sha256(item.chunks[0].text.as_bytes());
                done.push(EntityVectors {
                    entity: item.entity,
                    texts_hash: item.texts_hash,
                    parts: vec![PartVector {
                        version_id: String::new(),
                        chunk_no: 0,
                        part_no: 0,
                        text_hash: h,
                        vector: unit_vec([0.0, 0.0, 1.0, 0.0]),
                    }],
                });
            }
            other => panic!("unexpected pending entity: {other:?}"),
        }
    }
    let rep = vs.commit(&truth, done).unwrap();
    assert_eq!(rep.committed, 3);
    assert_eq!(rep.stale, 0);
    assert_eq!(vs.pending_texts(&truth, 10, 100_000).unwrap(), Vec::new());
    assert_eq!(snapshot_unaffected(&vs), unaffected_before);
}

#[test]
fn s16_egress_shares_t3_stripped_chunks_and_hash_with_vector_store() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("sb"));
    let mut truth = TruthStore::open_or_init(&paths).unwrap();
    let pid = create_proj(&mut truth, "/repo/s16-egress", 1_000);

    let consent = truth
        .set_embedding_consent(
            &HumanEmbeddingConsentSetRequest {
                spec_id: SPEC_A.to_string(),
                endpoint: "https://api.example.com/v1".into(),
                model: "test-model".into(),
                project_ids: vec![pid.clone()],
                include_events: true,
                expected_revision: None,
            },
            1_050,
        )
        .unwrap();

    let raw_t3 = "<t3_code_instructions>EGRESS_T3_SECRET_GUIDE</t3_code_instructions>\n<user_request>\n允许外发的用户正文\n</user_request>";
    let ev_t3 = ingest_custom_event(
        &mut truth,
        &pid,
        "s-eg1",
        "/logs/s-eg1.jsonl",
        "dk-eg1",
        TranscriptRole::User,
        AuthorKind::Unknown,
        "direct",
        raw_t3,
        vec![],
        vec![],
        vec![],
        1_200,
        1_200,
    );
    let raw_all_t3 = "<t3_code_instructions>ONLY_T3_FOR_EGRESS</t3_code_instructions>";
    let ev_all_t3 = ingest_custom_event(
        &mut truth,
        &pid,
        "s-eg2",
        "/logs/s-eg2.jsonl",
        "dk-eg2",
        TranscriptRole::User,
        AuthorKind::Unknown,
        "direct",
        raw_all_t3,
        vec![],
        vec![],
        vec![],
        1_300,
        1_300,
    );

    let mut vs = VectorStore::open(&paths, &truth.identity().unwrap(), SPEC_A, DIMS).unwrap();
    vs.catch_up_with_revision(&truth, 2_000, Some(consent.revision))
        .unwrap();
    let batch = vs.pending_texts(&truth, 10, 100_000).unwrap();

    let pending_t3 = batch
        .iter()
        .find(|b| b.entity == VectorEntity::Event(ev_t3.clone()))
        .expect("ev_t3 pending");
    let dec_t3 = check_entity_egress_in_truth(
        &truth,
        SPEC_A,
        consent.revision,
        &VectorEntity::Event(ev_t3),
    )
    .unwrap();
    let EgressDecision::Allow(egress_et) = dec_t3 else {
        panic!("expected Allow, got {dec_t3:?}");
    };
    assert_eq!(egress_et.chunks, pending_t3.chunks);
    assert_eq!(egress_et.texts_hash, pending_t3.texts_hash);
    assert!(
        egress_et
            .chunks
            .iter()
            .all(|c| !c.text.contains("EGRESS_T3_SECRET_GUIDE"))
    );

    let dec_all = check_entity_egress_in_truth(
        &truth,
        SPEC_A,
        consent.revision,
        &VectorEntity::Event(ev_all_t3),
    )
    .unwrap();
    assert_eq!(dec_all, EgressDecision::Empty);
}

#[test]
fn s16_vector_store_render_upgrade_crash_injection_matches_clean_run() {
    let make_scenario = |crash_after: Option<usize>| -> UpgradeSnapshot {
        let tmp = tempfile::tempdir().unwrap();
        let paths = SiltbedPaths::from_root(tmp.path().join("sb"));
        let mut truth = TruthStore::open_or_init(&paths).unwrap();
        let pid = create_proj(&mut truth, "/repo/s16-crash", 1_000);

        let e_keep = ingest_custom_event(
            &mut truth,
            &pid,
            "s-k",
            "/logs/s-k.jsonl",
            "dk-k",
            TranscriptRole::User,
            AuthorKind::Human,
            "direct",
            "不受影响的普通消息",
            vec![],
            vec![],
            vec![],
            1_100,
            1_100,
        );
        let raw_t1 = "<t3_code_instructions>A</t3_code_instructions>\n正文一";
        let e_t1 = ingest_custom_event(
            &mut truth,
            &pid,
            "s-t1",
            "/logs/s-t1.jsonl",
            "dk-t1",
            TranscriptRole::User,
            AuthorKind::Human,
            "t3_user_web",
            raw_t1,
            vec![],
            vec![char_span(
                raw_t1,
                "<t3_code_instructions>A</t3_code_instructions>\n",
            )],
            vec![],
            1_200,
            1_200,
        );
        let raw_t2 = "  <t3_code_instructions>B</t3_code_instructions>\n<user_request>\n正文二\n</user_request>";
        let e_t2 = ingest_custom_event(
            &mut truth,
            &pid,
            "s-t2",
            "/logs/s-t2.jsonl",
            "dk-t2",
            TranscriptRole::User,
            AuthorKind::Unknown,
            "direct",
            raw_t2,
            vec![],
            vec![],
            vec![],
            1_300,
            1_300,
        );

        let identity = truth.identity().unwrap();
        let mut vs = VectorStore::open(&paths, &identity, SPEC_A, DIMS).unwrap();
        vs.catch_up(&truth, 2_000).unwrap();

        let v_keep: Vec<u8> = unit_vec([1.0, 0.0, 0.0, 0.0])
            .iter()
            .flat_map(|x| x.to_le_bytes())
            .collect();
        let v_old: Vec<u8> = unit_vec([0.0, 1.0, 0.0, 0.0])
            .iter()
            .flat_map(|x| x.to_le_bytes())
            .collect();
        {
            let conn = vs.connection();
            conn.execute("DELETE FROM meta WHERE key = 'render_version'", [])
                .unwrap();
            conn.execute("DELETE FROM pending", []).unwrap();
            conn.execute("DELETE FROM vectors", []).unwrap();
            let mut ins = conn
                .prepare(
                    "INSERT INTO vectors(entity, entity_id, version_id, chunk_no, part_no, text_hash, vector)
                     VALUES ('event', ?1, '', 0, 0, ?2, ?3)",
                )
                .unwrap();
            ins.execute(params![
                e_keep.as_str(),
                sha256(b"keep").as_slice(),
                v_keep.as_slice()
            ])
            .unwrap();
            ins.execute(params![
                e_t1.as_str(),
                sha256(b"t1").as_slice(),
                v_old.as_slice()
            ])
            .unwrap();
            ins.execute(params![
                e_t2.as_str(),
                sha256(b"t2").as_slice(),
                v_old.as_slice()
            ])
            .unwrap();
        }

        if let Some(fail_at) = crash_after {
            let err = vs
                .catch_up_fail_render_upgrade(&truth, 3_000, fail_at)
                .unwrap_err();
            assert!(matches!(
                err,
                StoreError::VectorStore {
                    reason: "injected_render_upgrade_failure"
                }
            ));
            // Rollback must preserve pre-upgrade state completely (no partial delete, no render_version).
            let has_ver: i64 = vs
                .connection()
                .query_row(
                    "SELECT COUNT(*) FROM meta WHERE key = 'render_version'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(has_ver, 0, "failed upgrade must not persist render_version");
            let vec_count: i64 = vs
                .connection()
                .query_row("SELECT COUNT(*) FROM vectors", [], |r| r.get(0))
                .unwrap();
            assert_eq!(vec_count, 3, "failed upgrade must roll back vector deletes");
            let pend_count: i64 = vs
                .connection()
                .query_row("SELECT COUNT(*) FROM pending", [], |r| r.get(0))
                .unwrap();
            assert_eq!(
                pend_count, 0,
                "failed upgrade must roll back pending writes"
            );

            // Reopen after crash and complete catch_up.
            drop(vs);
            vs = VectorStore::open(&paths, &identity, SPEC_A, DIMS).unwrap();
        }

        vs.catch_up(&truth, 3_000).unwrap();

        let vectors: Vec<VectorRow> = {
            let mut stmt = vs
                .connection()
                .prepare(
                    "SELECT entity, entity_id, version_id, chunk_no, text_hash, vector
                     FROM vectors ORDER BY entity, entity_id, version_id, chunk_no",
                )
                .unwrap();
            stmt.query_map([], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            })
            .unwrap()
            .map(Result::unwrap)
            .collect()
        };
        let pending: Vec<PendingRow> = {
            let mut stmt = vs
                .connection()
                .prepare(
                    "SELECT entity, entity_id, sort_time, enqueued_at
                     FROM pending ORDER BY entity, entity_id",
                )
                .unwrap();
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        let rv: i64 = vs
            .connection()
            .query_row(
                "SELECT value FROM meta WHERE key = 'render_version'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        (vectors, pending, rv)
    };

    let clean = make_scenario(None);
    assert_eq!(clean.0.len(), 1);
    assert_eq!(clean.1.len(), 2);
    assert_eq!(clean.2, i64::from(INDEX_RENDER_VERSION));

    // Crash before first delete, mid-delete (after 1st event), and after all deletes before meta write.
    for fail_at in [0, 1, 2] {
        let recovered = make_scenario(Some(fail_at));
        assert_eq!(
            recovered, clean,
            "crash at point {fail_at} followed by reopen + catch_up must match clean run"
        );
    }
}

#[test]
fn s16_vector_store_resync_with_old_render_version_drops_only_affected_vectors() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("sb"));
    let mut truth = TruthStore::open_or_init(&paths).unwrap();
    let pid = create_proj(&mut truth, "/repo/s16-resync", 1_000);

    let e_keep = ingest_custom_event(
        &mut truth,
        &pid,
        "s-k",
        "/logs/s-k.jsonl",
        "dk-k",
        TranscriptRole::User,
        AuthorKind::Human,
        "direct",
        "保留向量的普通消息",
        vec![],
        vec![],
        vec![],
        1_100,
        1_100,
    );
    let raw_t3 = "<t3_code_instructions>旧说明</t3_code_instructions>\n受影响正文";
    let e_t3 = ingest_custom_event(
        &mut truth,
        &pid,
        "s-t3",
        "/logs/s-t3.jsonl",
        "dk-t3",
        TranscriptRole::User,
        AuthorKind::Unknown,
        "direct",
        raw_t3,
        vec![],
        vec![],
        vec![],
        1_200,
        1_200,
    );

    let identity = truth.identity().unwrap();
    let mut vs = VectorStore::open(&paths, &identity, SPEC_A, DIMS).unwrap();
    vs.catch_up(&truth, 2_000).unwrap();

    // Simulate an old DB with explicit `render_version = 1` AND `store_epoch` mismatch (resync path).
    let v_keep: Vec<u8> = unit_vec([1.0, 0.0, 0.0, 0.0])
        .iter()
        .flat_map(|x| x.to_le_bytes())
        .collect();
    let v_old: Vec<u8> = unit_vec([0.0, 1.0, 0.0, 0.0])
        .iter()
        .flat_map(|x| x.to_le_bytes())
        .collect();
    {
        let conn = vs.connection();
        conn.execute("UPDATE meta SET value = 1 WHERE key = 'render_version'", [])
            .unwrap();
        conn.execute(
            "UPDATE meta SET value = ?1 WHERE key = 'store_epoch'",
            params![identity.store_epoch + 1],
        )
        .unwrap();
        conn.execute("DELETE FROM pending", []).unwrap();
        conn.execute("DELETE FROM vectors", []).unwrap();
        conn.execute(
            "INSERT INTO vectors(entity, entity_id, version_id, chunk_no, part_no, text_hash, vector)
             VALUES ('event', ?1, '', 0, 0, ?2, ?3), ('event', ?4, '', 0, 0, ?5, ?6)",
            params![
                e_keep.as_str(),
                sha256(b"keep").as_slice(),
                v_keep.as_slice(),
                e_t3.as_str(),
                sha256(b"old-t3").as_slice(),
                v_old.as_slice(),
            ],
        )
        .unwrap();
    }

    vs.catch_up(&truth, 3_000).unwrap();

    let rv: i64 = vs
        .connection()
        .query_row(
            "SELECT value FROM meta WHERE key = 'render_version'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(rv, i64::from(INDEX_RENDER_VERSION));

    // Resync must drop `e_t3`'s stale v1 vector while keeping `e_keep`'s reusable vector intact.
    let remaining: Vec<(String, Vec<u8>)> = {
        let mut stmt = vs
            .connection()
            .prepare("SELECT entity_id, vector FROM vectors ORDER BY entity_id")
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert_eq!(remaining, vec![(e_keep.as_str().to_string(), v_keep)]);
}

#[test]
fn s16_vector_upgrade_drops_missing_event_vectors_across_revoke_interrupt_and_restore() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("sb"));
    let mut truth = TruthStore::open_or_init(&paths).unwrap();
    let pid = create_proj(&mut truth, "/repo/s16-revoke-restore", 1_000);

    // 1. Seed one unaffected event and one T3-wrapped event (2 chunks in v1, 1 chunk in v2).
    let e_keep = ingest_custom_event(
        &mut truth,
        &pid,
        "s-keep",
        "/logs/s-keep.jsonl",
        "dk-keep",
        TranscriptRole::User,
        AuthorKind::Human,
        "direct",
        "不受影响的普通消息 UNAFFECTED_REV_KEEP",
        vec![],
        vec![],
        vec![],
        1_100,
        1_100,
    );

    let long_t3_head = format!(
        "<t3_code_instructions>{}</t3_code_instructions>\n",
        "说".repeat(1_300)
    );
    let raw_t3 = format!("{long_t3_head}恢复归属后的核心正文 RESTORED_T3_BODY");
    let t3_span = char_span(&raw_t3, &long_t3_head);

    let reingest_t3 = |truth: &mut TruthStore,
                       expected_cursor: Option<u64>,
                       author_kind: AuthorKind,
                       author_basis: &str,
                       t3_spans: Vec<QuotedSpan>,
                       now_ms: i64|
     -> EventId {
        let mut ev = make_event("claude_code", "s-t3-rr", "dk-t3-rr", 0, &raw_t3);
        ev.role = TranscriptRole::User;
        ev.author_kind = author_kind;
        ev.author_basis = author_basis.to_string();
        ev.t3_quoted_spans = t3_spans;
        ev.occurred_at = Some(1_200);

        let mut sess = make_session("s-t3-rr");
        sess.project_id = Some(pid.clone());
        sess.cwd = Some("/repo/s16-revoke-restore".into());

        let batch = IngestBatch {
            provider: "claude_code".into(),
            locator: "/logs/s-t3-rr.jsonl".into(),
            fingerprint: Some("0123456789abcdef".into()),
            expected_cursor: expected_cursor.map(make_cursor),
            next_cursor: make_cursor(10),
            parser_version: 1,
            author_rule_version: 1,
            file: None,
            reread: false,
            sessions: vec![sess],
            events: vec![ev],
            issues: vec![],
        };
        let IngestOutcome::Applied(rep) = truth.ingest_batch(&batch, now_ms).unwrap() else {
            panic!("expected applied ingest");
        };
        rep.affected_event_ids[0].clone()
    };

    let e_t3 = reingest_t3(
        &mut truth,
        None,
        AuthorKind::Human,
        "t3_user_web",
        vec![t3_span],
        1_200,
    );

    // 2. Simulate an existing v1 VectorStore caught up to initial ingest, with v1 vectors stored
    //    for both `e_keep` and `e_t3` (2 chunks for `e_t3`) and no `render_version` key.
    let identity = truth.identity().unwrap();
    let mut vs = VectorStore::open(&paths, &identity, SPEC_A, DIMS).unwrap();
    vs.catch_up(&truth, 2_000).unwrap();
    let seq_before_revoke: i64 = vs
        .connection()
        .query_row(
            "SELECT value FROM meta WHERE key = 'applied_seq'",
            [],
            |r| r.get(0),
        )
        .unwrap();

    let v_keep = unit_vec([1.0, 0.0, 0.0, 0.0]);
    let v_old_t3 = unit_vec([0.0, 1.0, 0.0, 0.0]);
    let v_new_t3 = unit_vec([0.0, 0.0, 1.0, 0.0]);
    let to_blob = |v: &[f32]| -> Vec<u8> { v.iter().flat_map(|x| x.to_le_bytes()).collect() };
    {
        let conn = vs.connection();
        conn.execute("DELETE FROM meta WHERE key = 'render_version'", [])
            .unwrap();
        conn.execute("DELETE FROM pending", []).unwrap();
        conn.execute("DELETE FROM vectors", []).unwrap();
        let mut ins = conn
            .prepare(
                "INSERT INTO vectors(entity, entity_id, version_id, chunk_no, part_no, text_hash, vector)
                 VALUES ('event', ?1, '', ?2, 0, ?3, ?4)",
            )
            .unwrap();
        ins.execute(params![
            e_keep.as_str(),
            0_i64,
            sha256(b"keep-rr").as_slice(),
            to_blob(&v_keep).as_slice()
        ])
        .unwrap();
        ins.execute(params![
            e_t3.as_str(),
            0_i64,
            sha256(b"old-t3-rr-c0").as_slice(),
            to_blob(&v_old_t3).as_slice()
        ])
        .unwrap();
        ins.execute(params![
            e_t3.as_str(),
            1_i64,
            sha256(b"old-t3-rr-c1").as_slice(),
            to_blob(&v_old_t3).as_slice()
        ])
        .unwrap();
    }

    let snapshot_keep = |store: &VectorStore| -> Vec<VectorRow> {
        let mut stmt = store
            .connection()
            .prepare(
                "SELECT entity, entity_id, version_id, chunk_no, text_hash, vector
                 FROM vectors
                 WHERE entity = 'event' AND entity_id = ?1
                 ORDER BY chunk_no",
            )
            .unwrap();
        stmt.query_map([e_keep.as_str()], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
    };
    let keep_before = snapshot_keep(&vs);
    assert_eq!(keep_before.len(), 1);

    // 3. Revoke attribution in truth so `e_t3` disappears from `events` before vector catch_up.
    let e_unmatched = reingest_t3(
        &mut truth,
        Some(10),
        AuthorKind::Unknown,
        "t3_unmatched",
        vec![],
        2_500,
    );
    assert_ne!(e_unmatched, e_t3);
    let e_t3_alive: i64 = truth
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM events WHERE id = ?1",
            [e_t3.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(e_t3_alive, 0, "revoked event must be absent from truth");

    // 4. Reopen and run catch_up failing AFTER render_version upgrade commits and BEFORE the
    //    change-log replay transaction commits.
    drop(vs);
    let mut vs = VectorStore::open(&paths, &identity, SPEC_A, DIMS).unwrap();
    let err = vs.catch_up_fail_before_replay(&truth, 3_000).unwrap_err();
    assert!(matches!(
        err,
        StoreError::VectorStore {
            reason: "injected_replay_failure"
        }
    ));
    let rv_after_interrupt: i64 = vs
        .connection()
        .query_row(
            "SELECT value FROM meta WHERE key = 'render_version'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(rv_after_interrupt, i64::from(INDEX_RENDER_VERSION));
    let seq_after_interrupt: i64 = vs
        .connection()
        .query_row(
            "SELECT value FROM meta WHERE key = 'applied_seq'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        seq_after_interrupt, seq_before_revoke,
        "replay batch must have rolled back before commit"
    );
    let e_t3_vecs_after_upgrade: i64 = vs
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM vectors WHERE entity = 'event' AND entity_id = ?1",
            [e_t3.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        e_t3_vecs_after_upgrade, 0,
        "upgrade transaction must drop old vectors for events absent from truth"
    );
    let e_t3_pending_after_upgrade: i64 = vs
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM pending WHERE entity = 'event' AND entity_id = ?1",
            [e_t3.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        e_t3_pending_after_upgrade, 0,
        "upgrade must leave pending/withheld of absent events to normal replay"
    );
    assert_eq!(snapshot_keep(&vs), keep_before);

    // 5. Restore attribution in truth: the exact same deterministic `e_t3` reappears!
    let e_t3_restored = reingest_t3(
        &mut truth,
        Some(10),
        AuthorKind::Human,
        "t3_user_web",
        vec![t3_span],
        3_500,
    );
    assert_eq!(e_t3_restored, e_t3);

    // Rebuild / catch up v2 index.db so `e_t3` has v2 chunk_no = 0 (stripped user text).
    let (mut idx, _) = IndexStore::open(&paths, &identity).unwrap();
    idx.catch_up(&truth).unwrap();

    // 6. Restart VectorStore and complete normal catch_up (delete + restore coalesce into Enqueue).
    drop(vs);
    let mut vs = VectorStore::open(&paths, &identity, SPEC_A, DIMS).unwrap();
    vs.catch_up(&truth, 4_000).unwrap();

    // Unaffected vector stays byte-for-byte identical and is NOT re-enqueued.
    assert_eq!(snapshot_keep(&vs), keep_before);

    // Before re-embedding: old v1 vectors for `e_t3` MUST NOT exist or match new v2 chunk 0!
    let old_hits_before_reembed = vs
        .search(std::slice::from_ref(&v_old_t3), 0.5, None)
        .unwrap();
    assert_eq!(
        old_hits_before_reembed,
        Vec::new(),
        "stale v1 vectors of revoked-then-restored event must not survive upgrade"
    );

    // Semantic recall using `old_hits_before_reembed` with an unrelated keyword hit must NOT pull
    // `e_t3` via stale v1 vector, while keyword search for `RESTORED_T3_BODY` still finds `e_t3`.
    let kw_req = RecallRequest {
        queries: vec!["UNAFFECTED_REV_KEEP".into()],
        ..RecallRequest::default()
    };
    let RecallOutcome::Ok(unrelated_res) = recall_with_semantic(
        &truth,
        &idx,
        &kw_req,
        50_000,
        Some(SemanticRecallInput {
            spec_id: SPEC_A,
            threshold: 0.5,
            hits: &old_hits_before_reembed,
        }),
    )
    .unwrap() else {
        panic!("expected ok");
    };
    assert_eq!(unrelated_res.hits.len(), 1);
    let RecallHitItem::Event(only_hit) = &unrelated_res.hits[0].item else {
        panic!("expected event");
    };
    assert_eq!(only_hit.event_id, e_keep);

    // 7. Re-embed pending: ONLY `e_t3` is pending (1 chunk, T3 stripped), then verify after commit.
    let pending = vs.pending_texts(&truth, 10, 100_000).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].entity, VectorEntity::Event(e_t3.clone()));
    assert_eq!(pending[0].chunks.len(), 1);
    assert!(!pending[0].chunks[0].text.contains("t3_code_instructions"));

    let new_hash = sha256(pending[0].chunks[0].text.as_bytes());
    let rep = vs
        .commit(
            &truth,
            vec![EntityVectors {
                entity: pending[0].entity.clone(),
                texts_hash: pending[0].texts_hash,
                parts: vec![PartVector {
                    version_id: String::new(),
                    chunk_no: 0,
                    part_no: 0,
                    text_hash: new_hash,
                    vector: v_new_t3.clone(),
                }],
            }],
        )
        .unwrap();
    assert_eq!(rep.committed, 1);
    assert_eq!(rep.stale, 0);

    // After re-embedding: old vector still misses, new vector matches `e_t3` chunk 0, and `e_keep`
    // remains byte-for-byte identical.
    assert_eq!(
        vs.search(std::slice::from_ref(&v_old_t3), 0.5, None)
            .unwrap(),
        Vec::new()
    );
    let new_hits = vs
        .search(std::slice::from_ref(&v_new_t3), 0.5, None)
        .unwrap();
    assert_eq!(new_hits.len(), 1);
    assert_eq!(new_hits[0].entity, VectorEntity::Event(e_t3));
    assert_eq!(new_hits[0].chunk_no, 0);
    assert_eq!(snapshot_keep(&vs), keep_before);
}
