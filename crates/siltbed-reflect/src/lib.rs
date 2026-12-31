//! Background reflection config, prompt formatting, model invocation, and proposal verification
//! (`docs/REFLECT_PLAN.md` §2, §10.4).
//!
//! Dependency boundary (`AGENTS.md`): depends only on `siltbed-core` and `siltbed-embed`
//! (shared secret files and hardened HTTP client); never touches any database.

pub mod config;
pub mod detect;
pub mod engine;
pub mod error;
pub mod http;
pub mod parse;
pub mod probe;
pub mod process;
pub mod prompt;
pub mod types;

pub use engine::{
    ConfiguredReflectEngine, ReflectCallControl, ReflectEngine, ReflectRuntimePaths,
    StoppedSendingGuard,
};
pub use error::ReflectError;
pub use probe::{ProgramFingerprint, ReflectVendorHomes};
pub use types::{
    DropCounts, REFLECT_ASSISTANT_PREVIEW_CHARS, REFLECT_DAILY_SESSION_LIMIT,
    REFLECT_DEFAULT_MODEL, REFLECT_EXISTING_MEMORY_BODY_CHARS, REFLECT_MAX_EXISTING_MEMORIES,
    REFLECT_MAX_PROPOSALS_PER_SESSION, REFLECT_MAX_REQUEST_CHARS, REFLECT_MAX_SESSION_FAILURES,
    REFLECT_PENDING_PROPOSAL_LIMIT, REFLECT_QUIET_MS, REFLECT_USER_TURN_MAX_CHARS,
    ReflectEngineKind, ReflectExistingMemory, ReflectParseOutcome, ReflectProposalInput,
    ReflectTurn,
};

#[cfg(test)]
mod dependency_tests {
    use std::collections::{BTreeSet, HashMap, VecDeque};
    use std::path::Path;
    use std::process::Command;

    use serde_json::Value;

    fn host_target_triple() -> String {
        let output = Command::new("rustc")
            .arg("-vV")
            .output()
            .expect("run rustc -vV");
        assert!(output.status.success(), "rustc -vV failed");
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .find_map(|line| line.strip_prefix("host: ").map(str::trim))
            .expect("rustc -vV must report host triple")
            .to_owned()
    }

    #[test]
    fn siltbed_reflect_obeys_crate_dependency_boundary() {
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Cargo.toml");
        let host = host_target_triple();
        let output = Command::new("cargo")
            .args([
                "metadata",
                "--offline",
                "--locked",
                "--format-version",
                "1",
                "--filter-platform",
                &host,
                "--manifest-path",
            ])
            .arg(&manifest)
            .output()
            .expect("run cargo metadata --offline");
        assert!(
            output.status.success(),
            "cargo metadata failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let meta: Value = serde_json::from_slice(&output.stdout).unwrap();
        let packages = meta["packages"].as_array().unwrap();
        let mut id_to_name: HashMap<&str, &str> = HashMap::new();
        let mut root_id: Option<&str> = None;
        let mut direct_deps = BTreeSet::new();
        for pkg in packages {
            let id = pkg["id"].as_str().unwrap();
            let name = pkg["name"].as_str().unwrap();
            id_to_name.insert(id, name);
            if name == "siltbed-reflect" {
                root_id = Some(id);
                for dep in pkg["dependencies"].as_array().unwrap() {
                    if dep["kind"].is_null() {
                        direct_deps.insert(dep["name"].as_str().unwrap().to_owned());
                    }
                }
            }
        }
        let root_id = root_id.expect("siltbed-reflect must exist in metadata");
        assert!(direct_deps.contains("siltbed-core"));
        assert!(direct_deps.contains("siltbed-embed"));
        assert!(
            !direct_deps.contains("ureq"),
            "siltbed-reflect should reuse siltbed-embed HTTP client rather than depending directly on ureq"
        );

        let mut adj: HashMap<&str, Vec<&str>> = HashMap::new();
        for node in meta["resolve"]["nodes"].as_array().unwrap() {
            let id = node["id"].as_str().unwrap();
            let targets = node["deps"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|d| {
                    d["dep_kinds"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|k| k["kind"].is_null())
                })
                .map(|d| d["pkg"].as_str().unwrap())
                .collect();
            adj.insert(id, targets);
        }

        let mut visited = BTreeSet::from([root_id]);
        let mut names = BTreeSet::new();
        let mut queue = VecDeque::from([root_id]);
        while let Some(cur) = queue.pop_front() {
            if let Some(targets) = adj.get(cur) {
                for &next in targets {
                    if visited.insert(next) {
                        if let Some(&n) = id_to_name.get(next) {
                            names.insert(n.to_owned());
                        }
                        queue.push_back(next);
                    }
                }
            }
        }

        for forbidden in [
            "rusqlite",
            "siltbed-store",
            "siltbed-daemon",
            "siltbed-mcp",
            "siltbed-adapters",
            "siltbed-human-api",
            "siltbed-api",
            "siltbed-rpc",
            "siltbed-app",
        ] {
            assert!(
                !names.contains(forbidden),
                "siltbed-reflect must not depend on `{forbidden}`"
            );
        }
    }
}
