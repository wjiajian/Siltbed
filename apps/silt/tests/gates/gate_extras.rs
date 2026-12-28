//! Extra acceptance gates (§3.16):
//! - Credential redaction across transcripts, tool outputs, every `remember` field, queries & logs.
//! - Private file & directory permissions (0700 / 0600) even under `umask 000`.
//! - Debug-build test isolation guard rejecting real `HOME` with custom `SILTBED_HOME`.

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::json;
use siltbed_api::DAEMON_LOG_FILENAME;
use siltbed_core::api::agent::{AgentBootstrapRequest, AgentOpenRequest, AgentRecallRequest};
use siltbed_core::api::human::{
    HumanApproveRequest, HumanBackupRequest, HumanOpenRequest, HumanReviewRequest,
};
use siltbed_core::api::memory::{
    ApproveOutcome, MemoryRefInput, RememberOutcome, ValidationFailure,
};
use siltbed_core::api::rpc::{
    BootstrapProjectSelector, OpenOutcome, OpenTarget, ReadProjectSelector,
};
use siltbed_core::api::search::{RecallOutcome, RecallRequest};
use siltbed_core::model::{DomainError, RefKind};
use siltbed_core::paths::{SILTBED_HOME_ENV, SiltbedPaths};
use siltbed_core::recall::{RecallLayer, RecallProjectFilter};

use crate::common::{
    TestEnv, agy_log_path, agy_model_line, agy_tool_line, agy_user_line, append_lines,
    assert_no_bytes_under, claude_session_path, claude_tool_use_and_result_lines,
    claude_user_line_at, codex_command_line, codex_session_meta_line, codex_session_path,
    codex_user_line, init_fake_git_repo, mode_bits, offset_utc_rfc3339, real_home_dir_via_passwd,
    sample_context, sample_remember_req, silt_bin, wait_daemon_ready, wait_index_caught_up,
    wait_index_ready, wait_settled,
};

const CRED_CLAUDE_SESS: &str = "88888888-8888-4888-8888-888888888888";
const CRED_CODEX_SESS: &str = "019488a0-6001-7000-8000-000000000001";
const CRED_AGY_CONV: &str = "agy-gate-cred";

struct SyntheticCred {
    label: &'static str,
    /// Full text containing the synthetic credential as written into logs/fields.
    payload: String,
    /// Secret value substring that MUST NOT appear anywhere on disk, in RPC responses, or in logs.
    secret_needle: String,
}

/// Build 16 synthetic credentials with split literals so static secret scanners do not trigger.
fn synthetic_credentials() -> Vec<SyntheticCred> {
    let aws = ["AKIA", "9X8Y7Z6W5V4U3T2S1R0Q"].concat();
    let ghp = ["ghp_", "9kLmNpQrStUvWxYz0123456789AbCdEfGhIj"].concat();
    let glpat = ["glpat-", "SynGitLabTok9876543210XyZ"].concat();
    let openai = ["sk-", "proj-SynOpenAiKey9a8b7c6d5e4f3g2h1i0j"].concat();
    let anthropic = ["sk-ant-", "api03-SynAnthropicKey9a8b7c6d5e4f3g2h1i"].concat();
    let google = ["AIza", "SySynGoogleApiKey9876543210AbCdEfGh"].concat();
    let slack = ["xoxb-", "123456789012-1234567890123-SynSlackTok9a8b"].concat();
    let stripe = ["sk_live_", "SynStripeSecret9876543210AbCdEfGh"].concat();
    let npm = ["npm_", "SynNpmToken9876543210AbCdEfGhIjKlMn"].concat();
    let jwt = [
        "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.",
        "eyJzdWIiOiJzeW50aGV0aWMtOTg3NiJ9.",
        "SynJwtSig9a8b7c6d5e4f3g2h1i0jKlMnOp",
    ]
    .concat();
    let pem_body = "MIIEpAIBAAKCAQEA9synPemLineBody1234567890AbCdEfGh";
    let pem = [
        "-----BEGIN RSA ",
        "PRIVATE KEY-----\n",
        pem_body,
        "\n-----END RSA PRIVATE KEY-----",
    ]
    .concat();
    let bearer_val = "SynBearerVal9a8b7c6d5e4f3g2h1i0j";
    let bearer = ["Authorization: Bearer ", bearer_val].concat();
    let url_pass = "SynUrlPass9a8b7c6d";
    let url_cred = ["https://synuser:", url_pass, "@db.example.invalid/app"].concat();
    let curl_pass = "SynCurlPass8k7j6h5g4f3d";
    let curl_cred = [
        "curl -u synadmin:",
        curl_pass,
        " https://api.example.invalid",
    ]
    .concat();
    let kv_en_val = "SynKvSecret7x6c5v4b3n2m1q";
    let kv_en = ["api_secret = \"", kv_en_val, "\""].concat();
    let kv_zh_val = "SynCnPass9p8o7i6u5y4t3r";
    let kv_zh = ["数据库密码：", kv_zh_val].concat();

    vec![
        SyntheticCred {
            label: "aws",
            secret_needle: aws.clone(),
            payload: aws,
        },
        SyntheticCred {
            label: "github",
            secret_needle: ghp.clone(),
            payload: ghp,
        },
        SyntheticCred {
            label: "gitlab",
            secret_needle: glpat.clone(),
            payload: glpat,
        },
        SyntheticCred {
            label: "openai",
            secret_needle: openai.clone(),
            payload: openai,
        },
        SyntheticCred {
            label: "anthropic",
            secret_needle: anthropic.clone(),
            payload: anthropic,
        },
        SyntheticCred {
            label: "google",
            secret_needle: google.clone(),
            payload: google,
        },
        SyntheticCred {
            label: "slack",
            secret_needle: slack.clone(),
            payload: slack,
        },
        SyntheticCred {
            label: "stripe",
            secret_needle: stripe.clone(),
            payload: stripe,
        },
        SyntheticCred {
            label: "npm",
            secret_needle: npm.clone(),
            payload: npm,
        },
        SyntheticCred {
            label: "jwt",
            secret_needle: jwt.clone(),
            payload: jwt,
        },
        SyntheticCred {
            label: "pem",
            secret_needle: pem_body.to_string(),
            payload: pem,
        },
        SyntheticCred {
            label: "bearer",
            secret_needle: bearer_val.to_string(),
            payload: bearer,
        },
        SyntheticCred {
            label: "url_cred",
            secret_needle: url_pass.to_string(),
            payload: url_cred,
        },
        SyntheticCred {
            label: "curl_u",
            secret_needle: curl_pass.to_string(),
            payload: curl_cred,
        },
        SyntheticCred {
            label: "kv_en",
            secret_needle: kv_en_val.to_string(),
            payload: kv_en,
        },
        SyntheticCred {
            label: "kv_zh",
            secret_needle: kv_zh_val.to_string(),
            payload: kv_zh,
        },
    ]
}

fn record_result<T: serde::Serialize, E: std::fmt::Debug + std::fmt::Display>(
    dump: &mut String,
    res: &Result<T, E>,
) {
    match res {
        Ok(val) => {
            dump.push_str(&serde_json::to_string(val).unwrap());
            dump.push('\n');
        }
        Err(err) => {
            use std::fmt::Write as _;
            let _ = writeln!(dump, "{err} | {err:?}");
        }
    }
}

#[tokio::test]
async fn gate_credentials_never_enter_store_responses_or_daemon_logs() {
    let env = TestEnv::new("sbgcr");
    let repo = env.dir_path().join("repo-creds");
    init_fake_git_repo(&repo, "https://github.com/example/creds.git", "main");
    let cwd = repo.to_str().unwrap().to_string();

    let creds = synthetic_credentials();
    assert!(creds.len() >= 15);
    let ts = offset_utc_rfc3339(-60);

    // 1. Place synthetic credentials into all three vendors' transcript bodies AND tool outputs.
    let claude_path = claude_session_path(&env.home, "-repo-creds", CRED_CLAUDE_SESS);
    let mut claude_buf = String::new();
    for (i, c) in creds[0..6].iter().enumerate() {
        claude_buf.push_str(&claude_user_line_at(
            &cwd,
            CRED_CLAUDE_SESS,
            &format!("cred-cl-u-{i}"),
            &ts,
            true,
            &format!("Claude body credential {} -> {}", c.label, c.payload),
        ));
    }
    for (i, c) in creds[6..9].iter().enumerate() {
        claude_buf.push_str(&claude_tool_use_and_result_lines(
            &cwd,
            CRED_CLAUDE_SESS,
            &format!("cred-cl-t-{i}"),
            &ts,
            "Bash",
            &json!({"command": format!("echo {}", c.payload)}),
            &format!("tool output leaked {}", c.payload),
        ));
    }
    append_lines(&claude_path, &claude_buf);

    let codex_path = codex_session_path(
        &env.home,
        "2026/12/24",
        "2026-12-24T13-00-00",
        CRED_CODEX_SESS,
    );
    let mut codex_buf =
        codex_session_meta_line(CRED_CODEX_SESS, &cwd, "Codex Desktop", "user", &ts);
    let mut ord = 1;
    for c in &creds[9..13] {
        codex_buf.push_str(&codex_user_line(
            ord,
            &format!("cred-cx-u-{ord}"),
            &ts,
            &format!("Codex body credential {} -> {}", c.label, c.payload),
        ));
        ord += 1;
        codex_buf.push_str(&codex_command_line(
            ord,
            &format!("cred-cx-cmd-{ord}"),
            &ts,
            &format!("env TOKEN={}", c.payload),
            &format!("stdout {}", c.payload),
        ));
        ord += 1;
    }
    append_lines(&codex_path, &codex_buf);

    let agy_path = agy_log_path(&env.home, CRED_AGY_CONV);
    let mut agy_buf = String::new();
    let mut step = 1i64;
    for c in &creds[13..] {
        agy_buf.push_str(&agy_user_line(
            step,
            &ts,
            true,
            &format!("Antigravity body credential {} -> {}", c.label, c.payload),
        ));
        step += 1;
        agy_buf.push_str(&agy_model_line(
            step,
            &ts,
            "DONE",
            "Running command",
            Some(json!([{"name": "run_command", "args": {"CommandLine": format!("curl {}", c.payload)}}])),
        ));
        step += 1;
        agy_buf.push_str(&agy_tool_line(
            step,
            &ts,
            &format!("tool out {}", c.payload),
        ));
        step += 1;
    }
    append_lines(&agy_path, &agy_buf);

    // Start detached daemon with `RUST_LOG=info` so daemon logs are also thoroughly checked.
    let mut daemon = env.spawn_daemon(true, Some("info"));
    let agent = env.agent();
    let human = env.human();
    wait_daemon_ready(&human).await;
    wait_index_ready(&human).await;
    let mut response_dump = String::new();
    let scan_res = human.scan().await;
    record_result(&mut response_dump, &scan_res);
    let scan = scan_res.unwrap();
    assert_eq!(scan.source_errors, Vec::new());

    let mut extra_submitted_needles: Vec<String> = Vec::new();

    // 2. Place credentials into EVERY text field of `remember` (title, body, reason, quote, refs).
    let mut created_mem_ids = Vec::new();
    for (i, c) in creds.iter().enumerate() {
        // PEM has newlines which titles reject; use single-line form in title, full PEM in body/quote/reason.
        let single_line_payload = c.payload.replace('\n', " ");
        let mut req = sample_remember_req(
            &cwd,
            &format!("Cred title {i} {single_line_payload}"),
            &format!("Cred body {i} {}", c.payload),
            Some(&format!("cred/item-{i}")),
        );
        req.reason = format!("Cred reason {i} {}", c.payload);
        req.quote = Some(format!("Always keep {} safe", c.payload));
        req.refs = vec![MemoryRefInput {
            kind: RefKind::Url,
            value: single_line_payload,
        }];
        let out_res = agent.remember(&req).await;
        record_result(&mut response_dump, &out_res);
        let RememberOutcome::Written { state, .. } = out_res.unwrap() else {
            panic!("expected redacted Written outcome for cred {}", c.label);
        };
        created_mem_ids.push((state.memory_id, state.version_id));
    }
    assert_eq!(
        created_mem_ids.len(),
        creds.len(),
        "every sanitized remember entry must be written"
    );

    // 2b. Place a credential into `idempotency_key` (hashed before persistence, never echoed on
    // write, idempotent replay, or mismatch).
    let idem_secret = ["ghp_", "SynIdemKey9876543210AbCdEfGhIjKlMnOp"].concat();
    extra_submitted_needles.push(idem_secret.clone());

    let mut idem_req = sample_remember_req(
        &cwd,
        "Idempotency credential check",
        "Safe body for idempotency key check",
        Some("cred/idempotency"),
    );
    idem_req.idempotency_key = Some(idem_secret.clone());
    let idem_write_res = agent.remember(&idem_req).await;
    record_result(&mut response_dump, &idem_write_res);
    let RememberOutcome::Written {
        state: idem_state, ..
    } = idem_write_res.unwrap()
    else {
        panic!("expected Written for credential-bearing idempotency_key");
    };
    created_mem_ids.push((idem_state.memory_id, idem_state.version_id));

    let idem_replay_res = agent.remember(&idem_req).await;
    record_result(&mut response_dump, &idem_replay_res);
    assert!(
        matches!(
            idem_replay_res.unwrap(),
            RememberOutcome::IdempotentReplay(_)
        ),
        "expected IdempotentReplay for repeated credential-bearing idempotency_key"
    );

    let mut idem_mismatch_req = idem_req.clone();
    idem_mismatch_req.body = "Different body with same credential idempotency_key".to_string();
    let idem_mismatch_out = agent.remember(&idem_mismatch_req).await;
    record_result(&mut response_dump, &idem_mismatch_out);
    assert!(
        matches!(
            idem_mismatch_out.unwrap(),
            RememberOutcome::IdempotencyMismatch
        ),
        "expected IdempotencyMismatch for conflicting credential-bearing idempotency_key"
    );

    // 2c. Place a credential into `topic_key` in BOTH lowercase (passes syntax check, rejected by
    // redactor) and original mixed case (rejected by syntax check). Track the exact submitted
    // strings so both forms are scanned in responses and on disk.
    let topic_key_lower = creds[1].secret_needle.to_lowercase();
    extra_submitted_needles.push(topic_key_lower.clone());
    let bad_topic_lower_req = sample_remember_req(
        &cwd,
        "Identifier credential check lower",
        "Safe body for lowercase topic_key check",
        Some(&topic_key_lower),
    );
    let bad_topic_lower_out = agent.remember(&bad_topic_lower_req).await;
    record_result(&mut response_dump, &bad_topic_lower_out);
    assert_eq!(
        bad_topic_lower_out.unwrap(),
        RememberOutcome::ValidationFailed(ValidationFailure::Domain(
            DomainError::InvalidIdentifier { field: "topic_key" }
        )),
        "lowercase credential in topic_key must be rejected by redactor validation"
    );

    let topic_key_raw = creds[1].secret_needle.clone();
    extra_submitted_needles.push(topic_key_raw.clone());
    let bad_topic_raw_req = sample_remember_req(
        &cwd,
        "Identifier credential check raw case",
        "Safe body for raw-case topic_key check",
        Some(&topic_key_raw),
    );
    let bad_topic_raw_out = agent.remember(&bad_topic_raw_req).await;
    record_result(&mut response_dump, &bad_topic_raw_out);
    assert!(
        matches!(
            bad_topic_raw_out.unwrap(),
            RememberOutcome::ValidationFailed(ValidationFailure::Domain(
                DomainError::InvalidIdentifier { field: "topic_key" }
            ))
        ),
        "raw-case credential in topic_key must be rejected without leaking"
    );

    // 2d. Place a credential into `git_branch` (must be scrubbed to NULL while writing normally).
    let mut branch_cred_req = sample_remember_req(
        &cwd,
        "Branch credential check",
        "Safe body for branch check",
        Some("cred/branch-only"),
    );
    branch_cred_req.context.git_branch = Some(creds[0].secret_needle.clone());
    let branch_res = agent.remember(&branch_cred_req).await;
    record_result(&mut response_dump, &branch_res);
    let RememberOutcome::Written {
        state: branch_state,
        ..
    } = branch_res.unwrap()
    else {
        panic!("expected Written with scrubbed git_branch");
    };
    let branch_open_res = human
        .open(&HumanOpenRequest {
            target: OpenTarget::Memory {
                memory_id: branch_state.memory_id.clone(),
                version_id: Some(branch_state.version_id.clone()),
            },
            include_human_only_states: true,
        })
        .await;
    record_result(&mut response_dump, &branch_open_res);
    let OpenOutcome::Memory(branch_detail) = branch_open_res.unwrap() else {
        panic!("expected OpenOutcome::Memory for branch_state");
    };
    assert_eq!(
        branch_detail.version.title, "Branch credential check",
        "sanitized branch memory must be stored intact"
    );
    created_mem_ids.push((branch_state.memory_id, branch_state.version_id));

    // Approve several of them so they also appear in `bootstrap` and `backups`.
    let review_res = human.review(&HumanReviewRequest::default()).await;
    record_result(&mut response_dump, &review_res);
    let review = review_res.unwrap();
    for item in review.items.iter().take(4) {
        let approve_res = human
            .approve(&HumanApproveRequest {
                memory_id: item.memory_id.clone(),
                version_id: item.head_version_id.clone(),
                content_hash: item.head_content_hash,
                supersede_decision: None,
                reason: None,
                expected_state: None,
            })
            .await;
        record_result(&mut response_dump, &approve_res);
        assert!(matches!(
            approve_res.unwrap(),
            ApproveOutcome::Approved { .. }
        ));
    }
    let settled = wait_settled(&human).await;
    response_dump.push_str(&serde_json::to_string(&settled).unwrap());
    let bk_res = human.backup(&HumanBackupRequest::default()).await;
    record_result(&mut response_dump, &bk_res);
    let _ = bk_res.unwrap();

    // 3. Use credentials as recall search queries (must not leak into logs or responses).
    for chunk in creds.chunks(4) {
        let q: Vec<String> = chunk.iter().map(|c| c.secret_needle.clone()).collect();
        let ag_rec_res = agent
            .recall(&AgentRecallRequest {
                context: sample_context(&cwd),
                queries: q.clone(),
                layer: RecallLayer::All,
                project: ReadProjectSelector::All,
                after: None,
                before: None,
                as_of: None,
                include_current_session: true,
                limit: 10,
                cursor: None,
                caller: None,
            })
            .await;
        record_result(&mut response_dump, &ag_rec_res);
        let _ = ag_rec_res.unwrap();

        let hu_rec_res = human
            .recall(&RecallRequest {
                queries: q,
                layer: RecallLayer::All,
                projects: RecallProjectFilter::All,
                include_human_only_states: true,
                ..RecallRequest::default()
            })
            .await;
        record_result(&mut response_dump, &hu_rec_res);
        let _ = hu_rec_res.unwrap();
    }

    // Also inspect all memories via `open`, `bootstrap`, and transcript enumeration.
    let boot_res = agent
        .bootstrap(&AgentBootstrapRequest {
            context: sample_context(&cwd),
            project: BootstrapProjectSelector::Current,
            token_budget: None,
        })
        .await;
    record_result(&mut response_dump, &boot_res);
    let _ = boot_res.unwrap();

    for (mid, _) in &created_mem_ids {
        let open_m_res = human
            .open(&HumanOpenRequest {
                target: OpenTarget::Memory {
                    memory_id: mid.clone(),
                    version_id: None,
                },
                include_human_only_states: true,
            })
            .await;
        record_result(&mut response_dump, &open_m_res);
        let _ = open_m_res.unwrap();
    }

    let all_events_res = human
        .recall(&RecallRequest {
            queries: Vec::new(),
            layer: RecallLayer::Transcripts,
            projects: RecallProjectFilter::All,
            limit: 50,
            ..RecallRequest::default()
        })
        .await;
    record_result(&mut response_dump, &all_events_res);
    let RecallOutcome::Ok(all_events) = all_events_res.unwrap() else {
        panic!("expected Ok transcript enumeration");
    };
    for hit in &all_events.hits {
        if let siltbed_core::api::search::RecallHitItem::Event(ev) = &hit.item {
            let open_e_res = agent
                .open(&AgentOpenRequest {
                    context: sample_context(&cwd),
                    target: OpenTarget::Events {
                        event_id: ev.event_id.clone(),
                        session_id: None,
                        before: 0,
                        after: 0,
                        text_from: 0,
                    },
                })
                .await;
            record_result(&mut response_dump, &open_e_res);
            assert!(matches!(open_e_res.unwrap(), OpenOutcome::Events(_)));
        }
    }

    // The surrounding text did arrive, so the search below is not empty.
    for kept in [
        "Claude body credential",
        "Codex body credential",
        "Antigravity body credential",
        "Cred body 0",
    ] {
        assert!(response_dump.contains(kept), "{kept:?} was not stored");
    }

    // 4. Verify zero submitted credential needles in any API response (success, rejection, or error).
    let mut all_needles: Vec<String> = creds.iter().map(|c| c.secret_needle.clone()).collect();
    all_needles.extend(extra_submitted_needles);
    all_needles.sort();
    all_needles.dedup();

    for needle in &all_needles {
        assert!(
            !response_dump.contains(needle),
            "submitted credential ({needle:?}) leaked in RPC response"
        );
    }

    // 5. Shut down daemon and byte-scan EVERY file under `<root>` (including WAL, backups, log).
    let _ = human.shutdown().await.unwrap();
    assert!(daemon.wait_exit(Duration::from_secs(10)).success());

    let log_path = env.paths.run_dir().join(DAEMON_LOG_FILENAME);
    assert!(
        log_path.exists(),
        "expected daemon log at {}",
        log_path.display()
    );

    let needles: Vec<&str> = all_needles.iter().map(String::as_str).collect();
    assert_no_bytes_under(env.paths.root(), &needles);
}

fn collect_all_entries_recursive(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    out.push(dir.to_path_buf());
    let entries = fs::read_dir(dir).unwrap_or_else(|e| panic!("read_dir {}: {e}", dir.display()));
    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => panic!("read_dir entry under {}: {err}", dir.display()),
        };
        let path = entry.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => panic!("symlink_metadata {}: {err}", path.display()),
        };
        if meta.file_type().is_dir() {
            collect_all_entries_recursive(&path, out);
        } else {
            out.push(path);
        }
    }
}

#[tokio::test]
async fn gate_permissions_are_strictly_private_even_under_umask_000() {
    let env = TestEnv::new("sbgpm");
    let repo = env.dir_path().join("repo-perm");
    init_fake_git_repo(&repo, "https://github.com/example/perm.git", "main");
    let cwd = repo.to_str().unwrap().to_string();

    // Start daemon with `umask 000` (all group/other bits allowed by OS default).
    let mut daemon = env.spawn_daemon_with_umask(true, Some("info"), 0o000);
    let agent = env.agent();
    let human = env.human();
    wait_daemon_ready(&human).await;
    wait_index_ready(&human).await;

    // Exercise writes, indexing, and backup creation so every directory and artifact exists.
    let RememberOutcome::Written { state, .. } = agent
        .remember(&sample_remember_req(
            &cwd,
            "Permission gate memory",
            "Verify 0700 dirs and 0600 files under umask 000.",
            Some("perm/check"),
        ))
        .await
        .unwrap()
    else {
        panic!("expected Written");
    };
    let rev = human.review(&HumanReviewRequest::default()).await.unwrap();
    let _ = human
        .approve(&HumanApproveRequest {
            memory_id: state.memory_id,
            version_id: state.version_id,
            content_hash: rev.items[0].head_content_hash,
            supersede_decision: None,
            reason: None,
            expected_state: None,
        })
        .await
        .unwrap();
    let _ = wait_index_caught_up(&human).await;

    let bk = human.backup(&HumanBackupRequest::default()).await.unwrap();
    assert!(matches!(
        bk.outcome,
        siltbed_core::api::backup::BackupOutcome::Created(_)
    ));

    // Check key paths exist before asserting permissions across the entire `<root>` tree.
    assert!(env.paths.root().is_dir());
    assert!(env.paths.run_dir().is_dir());
    assert!(env.paths.backups_dir().is_dir());
    assert!(env.paths.daemon_lock().exists());
    assert!(env.paths.daemon_socket().exists());
    assert!(env.paths.run_dir().join(DAEMON_LOG_FILENAME).exists());
    assert!(env.paths.store_db().exists());
    assert!(env.paths.index_db().exists());

    let mut entries = Vec::new();
    collect_all_entries_recursive(env.paths.root(), &mut entries);
    for path in entries {
        let meta = fs::symlink_metadata(&path).unwrap();
        let bits = mode_bits(&path);
        if meta.file_type().is_dir() {
            assert_eq!(
                bits,
                0o700,
                "directory {} must be 0700 under umask 000, got {:04o}",
                path.display(),
                bits
            );
        } else {
            assert_eq!(
                bits,
                0o600,
                "file/socket {} must be 0600 under umask 000, got {:04o}",
                path.display(),
                bits
            );
        }
    }

    let _ = human.shutdown().await.unwrap();
    assert!(daemon.wait_exit(Duration::from_secs(10)).success());
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn gate_debug_daemon_refuses_real_home_with_custom_data_dir() {
    let Some(real_home) = real_home_dir_via_passwd() else {
        panic!("expected passwd entry for current uid");
    };
    let env = TestEnv::new("sbgiso");

    // The socket path under this root is too long to bind. So even if the check under test is
    // broken, the daemon stops before it reads any real transcript.
    let unusable_root = env.dir_path().join("x".repeat(120));
    let unusable = SiltbedPaths::from_root(unusable_root.clone());
    assert!(unusable.validated_daemon_socket().is_err());

    let out = Command::new(silt_bin())
        .arg("daemon")
        .env_clear()
        .env("HOME", &real_home)
        .env(SILTBED_HOME_ENV, &unusable_root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run silt daemon for isolation check");

    assert!(
        !out.status.success(),
        "debug daemon must refuse to start with custom SILTBED_HOME and real HOME"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("refusing to start debug daemon"),
        "unexpected stderr: {stderr}"
    );
    assert!(
        !unusable_root.exists(),
        "rejected daemon must not create its data directory"
    );

    // Control: with HOME set to the test's isolated temp directory, the daemon starts normally.
    let mut daemon = env.spawn_daemon(false, None);
    let human = env.human();
    wait_daemon_ready(&human).await;
    let _ = human.shutdown().await.unwrap();
    assert!(daemon.wait_exit(Duration::from_secs(5)).success());
}
