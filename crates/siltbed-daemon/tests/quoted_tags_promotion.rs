//! End-to-end tests verifying quoted-tag pairing (`VENDOR_FORMATS.md` §0) across every adapter
//! that recognizes quoted tags (`ClaudeAdapter` and `AntigravityAdapter`), running the complete
//! parse -> ingest -> remember -> verify -> `render_bootstrap` pipeline.

mod common;

use std::fs;

use serde_json::json;
use siltbed_adapters::{
    AntigravityAdapter, ClaudeAdapter, ParseLimits, SourceState, TranscriptAdapter, VendorHomes,
};
use siltbed_core::ingest::NormalizedEvent;
use siltbed_core::model::{AuthorKind, EffectiveBasis};
use tempfile::TempDir;

use common::{PHRASE, StoreEnv, cursor};

const CLAUDE_SID: &str = "11111111-1111-4111-8111-111111111111";
const AGY_SID: &str = "brain-quoted-tags";

fn parse_claude_blocks(parts: &[&str]) -> NormalizedEvent {
    let dir = TempDir::new().unwrap();
    let path = dir
        .path()
        .join("projects/work")
        .join(format!("{CLAUDE_SID}.jsonl"));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let blocks: Vec<_> = parts
        .iter()
        .map(|text| json!({"type": "text", "text": text}))
        .collect();
    let line = json!({
        "type": "user",
        "uuid": "u-tag-1",
        "timestamp": "2026-12-23T01:00:00.000Z",
        "origin": {"kind": "human"},
        "message": {"role": "user", "content": blocks},
    });
    fs::write(&path, format!("{line}\n")).unwrap();
    let src = ClaudeAdapter
        .discover(&VendorHomes {
            claude: Some(dir.path().into()),
            ..VendorHomes::default()
        })
        .sources
        .remove(0);
    ClaudeAdapter
        .open(&src, &SourceState::default())
        .unwrap()
        .next_batch(&ParseLimits::default())
        .unwrap()
        .events
        .remove(0)
}

fn parse_antigravity_blocks(parts: &[&str]) -> NormalizedEvent {
    let dir = TempDir::new().unwrap();
    let logs = dir.path().join(format!(
        "antigravity/brain/{AGY_SID}/.system_generated/logs"
    ));
    fs::create_dir_all(&logs).unwrap();
    let mut blocks = vec![json!({"type": "text", "text": "<USER_REQUEST>"})];
    for text in parts {
        blocks.push(json!({"type": "text", "text": text}));
    }
    blocks.push(json!({"type": "text", "text": "</USER_REQUEST>"}));
    let line = json!({
        "step_index": 1,
        "source": "USER_EXPLICIT",
        "type": "USER_INPUT",
        "status": "DONE",
        "created_at": "2026-12-23T01:00:00.000Z",
        "content": blocks,
    });
    fs::write(logs.join("transcript_full.jsonl"), format!("{line}\n")).unwrap();
    let src = AntigravityAdapter
        .discover(&VendorHomes {
            gemini: Some(dir.path().into()),
            ..VendorHomes::default()
        })
        .sources
        .remove(0);
    AntigravityAdapter
        .open(&src, &SourceState::default())
        .unwrap()
        .next_batch(&ParseLimits::default())
        .unwrap()
        .events
        .remove(0)
}

fn check_pipeline(
    provider: &str,
    sid: &str,
    event: NormalizedEvent,
    expect_promoted: bool,
    label: &str,
) {
    assert_eq!(event.author_kind, AuthorKind::Human, "{label}");
    let ts = event.occurred_at.unwrap();
    let mut env = StoreEnv::new(provider, sid, ts);
    env.ingest("/src", None, cursor(100), vec![event], ts + 1);
    env.remember_phrase(ts + 2);
    let (promoted, revoked) = env.verify(ts + 3);
    let bases = env.bootstrap_bases(ts + 4);
    let rendered = env.bootstrap_rendered(ts + 4);

    if expect_promoted {
        assert_eq!((promoted, revoked), (1, 0), "{label}: expected promotion");
        assert_eq!(bases, vec![EffectiveBasis::HumanVerbatim], "{label}");
        assert!(rendered.contains(PHRASE), "{label}: rendered={rendered:?}");
    } else {
        assert_eq!(
            (promoted, revoked),
            (0, 0),
            "{label}: must not auto-promote"
        );
        assert_eq!(bases, Vec::<EffectiveBasis>::new(), "{label}");
        assert!(
            rendered.is_empty(),
            "{label}: must not render into bootstrap, got {rendered:?}"
        );
    }
}

#[test]
fn nested_keyed_tags_inside_unkeyed_block_never_promote_in_claude_or_antigravity() {
    type AdapterCase<'a> = (&'a str, &'a str, &'a str, fn(&[&str]) -> NormalizedEvent);
    let adapters: [AdapterCase<'_>; 2] = [
        (
            "claude_code",
            CLAUDE_SID,
            "pasted_content",
            parse_claude_blocks,
        ),
        ("antigravity", AGY_SID, "SKILL", parse_antigravity_blocks),
    ];

    for (provider, sid, tag, parse) in adapters {
        let cases = [
            // Reviewer's three nested cases: inner normal, inner mismatched id, inner malformed id.
            (
                "nested_inner_normal",
                format!(
                    "<{tag}><{tag} id='a'>x</{tag}></{tag}>\n\n{PHRASE}\n\n<{tag}><{tag}></{tag} id='a'></{tag}>"
                ),
                false,
            ),
            (
                "nested_inner_mismatched_id",
                format!("<{tag}><{tag} id='a'>x</{tag} id='b'></{tag}>\n\n{PHRASE}"),
                false,
            ),
            (
                "nested_inner_malformed_id",
                format!("<{tag}><{tag} id=''>x</{tag}></{tag}>\n\n{PHRASE}"),
                false,
            ),
            // Inner id closes properly, leaving outer unkeyed block still open.
            (
                "inner_id_closed_outer_still_open",
                format!("<{tag}><{tag} id='a'>x</{tag} id='a'>\n\n{PHRASE}"),
                false,
            ),
            // Keyed close inside unkeyed block must be ignored, leaving outer open.
            (
                "keyed_close_in_unkeyed_block",
                format!("<{tag}>x</{tag} id='a'>\n\n{PHRASE}"),
                false,
            ),
            // Control group: genuinely outside closed outer + inner keyed block -> promotes!
            (
                "control_outside_closed_nested",
                format!("<{tag}><{tag} id='a'>x</{tag} id='a'></{tag}>\n\n{PHRASE}"),
                true,
            ),
        ];

        for (case_name, body, expect_promoted) in cases {
            // Whole single block.
            let unsplit_ev = parse(&[&body]);
            check_pipeline(
                provider,
                sid,
                unsplit_ev,
                expect_promoted,
                &format!("{provider}/{case_name}/unsplit"),
            );

            // Split directly between `i` and `d` of `id=`.
            let at = body.find("id=").expect("case must contain id=") + 1;
            let split_ev = parse(&[&body[..at], &body[at..]]);
            check_pipeline(
                provider,
                sid,
                split_ev,
                expect_promoted,
                &format!("{provider}/{case_name}/split_id"),
            );
        }
    }
}
