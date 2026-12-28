//! Dependency boundary verification for `siltbed-app` and `siltbed-mcp` (§3, §11.3, §11.4).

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
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout
        .lines()
        .find_map(|line| line.strip_prefix("host: ").map(str::trim))
        .expect("rustc -vV must report host triple")
        .to_string()
}

fn workspace_metadata() -> Value {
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
    serde_json::from_slice(&output.stdout).expect("parse cargo metadata JSON")
}

/// Collect all transitive normal (non-dev, non-build) dependency package names for `root_pkg`.
fn transitive_normal_deps(meta: &Value, root_pkg: &str) -> BTreeSet<String> {
    let packages = meta["packages"].as_array().expect("packages array");
    let mut id_to_name: HashMap<&str, &str> = HashMap::new();
    let mut root_id: Option<&str> = None;
    for pkg in packages {
        let id = pkg["id"].as_str().unwrap();
        let name = pkg["name"].as_str().unwrap();
        id_to_name.insert(id, name);
        if name == root_pkg {
            root_id = Some(id);
        }
    }
    let root_id = root_id.unwrap_or_else(|| panic!("package `{root_pkg}` not found in metadata"));

    let nodes = meta["resolve"]["nodes"].as_array().expect("resolve nodes");
    let mut adj: HashMap<&str, Vec<&str>> = HashMap::new();
    for node in nodes {
        let id = node["id"].as_str().unwrap();
        let mut normal_targets = Vec::new();
        for dep in node["deps"].as_array().unwrap() {
            let dep_id = dep["pkg"].as_str().unwrap();
            let is_normal = dep["dep_kinds"]
                .as_array()
                .unwrap()
                .iter()
                .any(|k| k["kind"].is_null());
            if is_normal {
                normal_targets.push(dep_id);
            }
        }
        adj.insert(id, normal_targets);
    }

    let mut visited_ids = BTreeSet::new();
    let mut names = BTreeSet::new();
    let mut queue = VecDeque::new();
    queue.push_back(root_id);
    visited_ids.insert(root_id);

    while let Some(cur) = queue.pop_front() {
        if let Some(targets) = adj.get(cur) {
            for &next in targets {
                if visited_ids.insert(next) {
                    if let Some(&name) = id_to_name.get(next) {
                        names.insert(name.to_string());
                    }
                    queue.push_back(next);
                }
            }
        }
    }
    names
}

fn direct_normal_deps(meta: &Value, root_pkg: &str) -> BTreeSet<String> {
    let pkg = meta["packages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"].as_str() == Some(root_pkg))
        .unwrap_or_else(|| panic!("package `{root_pkg}` not found"));
    pkg["dependencies"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|d| d["kind"].is_null())
        .map(|d| d["name"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn siltbed_app_and_siltbed_mcp_obey_strict_crate_dependency_boundaries() {
    let meta = workspace_metadata();

    let app_deps = transitive_normal_deps(&meta, "siltbed-app");
    for forbidden in [
        "siltbed-store",
        "siltbed-daemon",
        "siltbed-embed",
        "siltbed-adapters",
        "siltbed-mcp",
        "rusqlite",
        "tauri",
    ] {
        assert!(
            !app_deps.contains(forbidden),
            "siltbed-app normal dependency graph must not contain `{forbidden}`"
        );
    }
    assert!(app_deps.contains("siltbed-core"));
    assert!(app_deps.contains("siltbed-human-api"));
    assert!(app_deps.contains("siltbed-rpc"));

    let mcp_deps = transitive_normal_deps(&meta, "siltbed-mcp");
    for forbidden in [
        "siltbed-human-api",
        "siltbed-app",
        "siltbed-store",
        "siltbed-daemon",
        "siltbed-embed",
        "siltbed-adapters",
        "rusqlite",
        "tauri",
    ] {
        assert!(
            !mcp_deps.contains(forbidden),
            "siltbed-mcp normal dependency graph must not contain `{forbidden}`"
        );
    }
    let mcp_direct = direct_normal_deps(&meta, "siltbed-mcp");
    assert!(
        !mcp_direct.contains("siltbed-rpc"),
        "siltbed-mcp must not directly depend on siltbed-rpc"
    );
    assert!(mcp_direct.contains("siltbed-api"));
    assert!(mcp_direct.contains("siltbed-core"));
}
