#![cfg(unix)]
#![allow(clippy::too_many_lines)]

use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use siltbed_core::paths::{SILTBED_HOME_ENV, SiltbedPaths};
use siltbed_store::{TruthStore, create_backup, list_backups, rotate_backups};

fn silt_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_silt"))
}

fn mode_bits(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn write_executable(path: &Path, content: &str) {
    fs::write(path, content).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// Isolated test harness rooted in `/tmp` with a fake `claude` script on `PATH`.
struct SetupEnv {
    tmp: tempfile::TempDir,
    home: PathBuf,
    fake_bin: PathBuf,
    claude_log: PathBuf,
}

impl SetupEnv {
    fn new(prefix: &str) -> Self {
        let tmp = tempfile::Builder::new()
            .prefix(prefix)
            .tempdir_in("/tmp")
            .expect("create short /tmp dir");
        let home = tmp.path().join("u");
        let fake_bin = tmp.path().join("bin");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&fake_bin).unwrap();
        let claude_log = tmp.path().join("claude_calls.log");
        Self {
            tmp,
            home,
            fake_bin,
            claude_log,
        }
    }

    fn paths(&self) -> SiltbedPaths {
        SiltbedPaths::from_root(self.home.join(".siltbed"))
    }

    fn stable_silt(&self) -> PathBuf {
        self.home.join(".siltbed").join("bin").join("silt")
    }

    fn create_all_client_homes(&self) {
        fs::create_dir_all(self.home.join(".claude")).unwrap();
        fs::create_dir_all(self.home.join(".codex")).unwrap();
        fs::create_dir_all(self.home.join(".gemini")).unwrap();
    }

    /// Install a fake `claude` CLI script that logs every invocation and maintains
    /// a simulated user-scoped MCP entry in `$HOME/.claude.json`.
    fn install_fake_claude(&self) {
        let script = format!(
            r#"#!/bin/sh
set -eu
LOG="{log}"
printf '%s\n' "$*" >> "$LOG"
STATE="$HOME/.claude_fake_siltbed_cmd"
CLAUDE_JSON="$HOME/.claude.json"

if [ "$#" -ge 3 ] && [ "$1" = "mcp" ] && [ "$2" = "get" ] && [ "$3" = "siltbed" ]; then
  if [ -f "$STATE" ]; then
    CMD="$(sed -n '1p' "$STATE")"
    ARGS="$(sed -n '2p' "$STATE")"
    printf 'siltbed:\n  Scope: User config (available in all your projects)\n  Status: - Not checked (folder not trusted; run `claude` here)\n  Type: stdio\n  Command: %s\n  Args: %s\n\nTo remove this server, run: claude mcp remove siltbed -s user\n' "$CMD" "$ARGS"
    exit 0
  else
    printf 'No MCP server named "siltbed".\n' >&2
    exit 1
  fi
fi

if [ "$#" -ge 6 ] && [ "$1" = "mcp" ] && [ "$2" = "add" ]; then
  # Expected: mcp add --scope user siltbed -- <silt> mcp --client claude_code
  shift 6
  BIN="$1"
  shift
  printf '%s\n%s\n' "$BIN" "$*" > "$STATE"
  # Also mirror into $HOME/.claude.json so read-only `silt doctor` observes it.
  ESC_BIN="$(printf '%s' "$BIN" | sed 's/\\/\\\\/g; s/"/\\"/g')"
  printf '{{\n  "mcpServers": {{\n    "siltbed": {{\n      "command": "%s",\n      "args": ["mcp", "--client", "claude_code"]\n    }}\n  }}\n}}\n' "$ESC_BIN" > "$CLAUDE_JSON"
  exit 0
fi

if [ "$#" -ge 4 ] && [ "$1" = "mcp" ] && [ "$2" = "remove" ]; then
  rm -f "$STATE" "$CLAUDE_JSON"
  exit 0
fi

printf 'unexpected args: %s\n' "$*" >&2
exit 2
"#,
            log = self.claude_log.display()
        );
        write_executable(&self.fake_bin.join("claude"), &script);
    }

    fn path_with_fake_claude(&self) -> OsString {
        let mut p = OsString::from(&self.fake_bin);
        p.push(":/usr/bin:/bin");
        p
    }

    fn run_silt(&self, args: &[&str], with_fake_claude: bool) -> Output {
        let mut cmd = Command::new(silt_bin());
        cmd.args(args)
            .env_clear()
            .env("HOME", &self.home)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if with_fake_claude {
            cmd.env("PATH", self.path_with_fake_claude());
        } else {
            // Minimal system PATH guaranteed not to contain the test's fake `claude`.
            cmd.env("PATH", "/nonexistent-empty-path");
        }
        cmd.output().expect("run silt")
    }

    fn read_claude_calls(&self) -> Vec<String> {
        match fs::read_to_string(&self.claude_log) {
            Ok(s) => s.lines().map(ToString::to_string).collect(),
            Err(_) => Vec::new(),
        }
    }
}

#[test]
fn fresh_install_all_three_clients_doctor_and_clean_uninstall() {
    let env = SetupEnv::new("sbm5f");
    env.create_all_client_homes();
    env.install_fake_claude();

    let out = env.run_silt(&["setup", "--yes"], true);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "setup failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("/hooks"),
        "expected Codex /hooks trust reminder:\n{stdout}"
    );

    let stable = env.stable_silt();
    let stable_str = stable.to_str().unwrap();
    let link_meta = fs::symlink_metadata(&stable).expect("stable symlink created");
    assert!(link_meta.file_type().is_symlink());
    let installed_program = fs::canonicalize(&stable).unwrap();
    assert_eq!(
        installed_program.parent().unwrap(),
        fs::canonicalize(env.home.join(".siltbed").join("programs")).unwrap()
    );
    let installed_name = installed_program.file_name().unwrap().to_str().unwrap();
    assert!(installed_name.starts_with("silt-") && installed_name.len() == "silt-".len() + 16);
    assert_eq!(mode_bits(&installed_program), 0o700);
    assert_eq!(
        siltbed_core::hash::sha256_hex(&fs::read(&installed_program).unwrap()),
        siltbed_core::hash::sha256_hex(&fs::read(silt_bin()).unwrap())
    );

    // Verify Claude Code settings.json structure (exact hook, no `matcher`).
    let claude_settings_path = env.home.join(".claude").join("settings.json");
    let claude_json: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&claude_settings_path).unwrap()).unwrap();
    let ss_entries = claude_json["hooks"]["SessionStart"].as_array().unwrap();
    assert_eq!(ss_entries.len(), 1);
    let entry_obj = ss_entries[0].as_object().unwrap();
    assert!(!entry_obj.contains_key("matcher"));
    let expected_claude_cmd = format!("{stable_str} hook session-start --client claude_code");
    assert_eq!(
        ss_entries[0],
        serde_json::json!({
            "hooks": [{
                "type": "command",
                "command": expected_claude_cmd,
                "timeout": 5
            }]
        })
    );

    // Verify fake `claude` CLI calls (initial plan + locked re-plan + mcp add).
    let calls = env.read_claude_calls();
    assert_eq!(
        calls,
        vec![
            "mcp get siltbed".to_string(),
            "mcp get siltbed".to_string(),
            format!("mcp add --scope user siltbed -- {stable_str} mcp --client claude_code"),
        ]
    );

    // Verify Codex config.toml structure.
    let codex_path = env.home.join(".codex").join("config.toml");
    let codex_raw = fs::read_to_string(&codex_path).unwrap();
    let codex_doc: toml_edit::DocumentMut = codex_raw.parse().unwrap();
    let mcp = codex_doc["mcp_servers"]["siltbed"].as_table().unwrap();
    assert_eq!(mcp["command"].as_str(), Some(stable_str));
    let args: Vec<&str> = mcp["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(args, vec!["mcp", "--client", "codex"]);
    let env_vars: Vec<&str> = mcp["env_vars"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(env_vars, vec!["T3CODE_THREAD_ID"]);

    let hooks_aot = codex_doc["hooks"]["SessionStart"]
        .as_array_of_tables()
        .unwrap();
    assert_eq!(hooks_aot.len(), 1);
    let inner_hook = hooks_aot
        .get(0)
        .unwrap()
        .get("hooks")
        .unwrap()
        .as_array()
        .unwrap()
        .get(0)
        .unwrap()
        .as_inline_table()
        .unwrap();
    assert_eq!(inner_hook.get("type").unwrap().as_str(), Some("command"));
    assert_eq!(
        inner_hook.get("command").unwrap().as_str(),
        Some(format!("{stable_str} hook session-start --client codex").as_str())
    );
    assert_eq!(inner_hook.get("timeout").unwrap().as_integer(), Some(5));

    // Verify Antigravity mcp_config.json structure.
    let ag_path = env
        .home
        .join(".gemini")
        .join("config")
        .join("mcp_config.json");
    let ag_json: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&ag_path).unwrap()).unwrap();
    assert_eq!(
        ag_json["mcpServers"]["siltbed"],
        serde_json::json!({
            "command": stable_str,
            "args": ["mcp", "--client", "antigravity"]
        })
    );

    // Verify permissions on file_safety directory and ledger.
    let safety_dir = env.paths().backups_dir().join("file_safety");
    let ledger = safety_dir.join("ledger.jsonl");
    assert_eq!(mode_bits(&safety_dir), 0o700);
    assert_eq!(mode_bits(&ledger), 0o600);

    // Verify `silt doctor` reports all three configured & runnable.
    let doc_out = env.run_silt(&["doctor"], true);
    let doc_stdout = String::from_utf8_lossy(&doc_out.stdout);
    assert!(doc_out.status.success(), "doctor failed:\n{doc_stdout}");
    assert!(doc_stdout.contains("symlink:") && doc_stdout.contains("(ok)"));
    assert!(
        doc_stdout
            .contains("claude_code:  hook: configured (runnable); mcp: configured (runnable)"),
        "{doc_stdout}"
    );
    assert!(
        doc_stdout
            .contains("codex:        mcp: configured (runnable); hook: configured (runnable)"),
        "{doc_stdout}"
    );
    assert!(
        doc_stdout.contains("antigravity:  mcp: configured (runnable)"),
        "{doc_stdout}"
    );

    // Uninstall removes files that setup created from scratch and invokes `claude mcp remove`.
    let un_out = env.run_silt(&["setup", "--uninstall", "--yes"], true);
    assert!(
        un_out.status.success(),
        "uninstall failed:\n{}\n{}",
        String::from_utf8_lossy(&un_out.stdout),
        String::from_utf8_lossy(&un_out.stderr)
    );
    assert!(!claude_settings_path.exists());
    assert!(!codex_path.exists());
    assert!(!ag_path.exists());
    let calls_after = env.read_claude_calls();
    assert_eq!(
        calls_after.last().map(String::as_str),
        Some("mcp remove --scope user siltbed")
    );
}

#[test]
fn existing_configs_preserve_content_permissions_idempotency_and_both_uninstall_modes() {
    let env = SetupEnv::new("sbm5e");
    env.create_all_client_homes();
    env.install_fake_claude();

    let claude_path = env.home.join(".claude").join("settings.json");
    let claude_orig = "{\n  \"z_key\": \"sentinel-secret-do-not-log\",\n  \"a_key\": 1.00,\n  \"hooks\": {\n    \"SessionStart\": [\n      {\"matcher\": \"compact\", \"hooks\": [{\"type\": \"command\", \"command\": \"echo keep\"}]}\n    ]\n  }\n}\n";
    fs::write(&claude_path, claude_orig).unwrap();
    fs::set_permissions(&claude_path, fs::Permissions::from_mode(0o644)).unwrap();

    let codex_path = env.home.join(".codex").join("config.toml");
    let codex_orig = "# Codex top comment\nmodel = \"o3\"\n\n[mcp_servers.alpha]\ncommand = \"/usr/bin/alpha\"\nargs = [\"--serve\"]\n";
    fs::write(&codex_path, codex_orig).unwrap();
    fs::set_permissions(&codex_path, fs::Permissions::from_mode(0o640)).unwrap();

    let ag_dir = env.home.join(".gemini").join("config");
    fs::create_dir_all(&ag_dir).unwrap();
    let ag_path = ag_dir.join("mcp_config.json");
    let ag_orig = "{\n  \"mcpServers\": {\n    \"zeta\": {\"command\": \"/bin/z\"},\n    \"alpha\": {\"command\": \"/bin/a\"}\n  },\n  \"extra\": \"keep-me\"\n}\n";
    fs::write(&ag_path, ag_orig).unwrap();
    fs::set_permissions(&ag_path, fs::Permissions::from_mode(0o644)).unwrap();

    // First install.
    let out1 = env.run_silt(&["setup", "--yes"], true);
    assert!(out1.status.success());

    // Original permissions preserved; backups are 0600 and ledger contains no secrets/contents.
    assert_eq!(mode_bits(&claude_path), 0o644);
    assert_eq!(mode_bits(&codex_path), 0o640);
    assert_eq!(mode_bits(&ag_path), 0o644);

    let safety_dir = env.paths().backups_dir().join("file_safety");
    let ledger_text = fs::read_to_string(safety_dir.join("ledger.jsonl")).unwrap();
    assert!(!ledger_text.contains("sentinel-secret-do-not-log"));
    assert!(!ledger_text.contains("Codex top comment"));
    assert!(!ledger_text.contains("keep-me"));
    for entry in fs::read_dir(&safety_dir).unwrap() {
        let entry = entry.unwrap();
        assert_eq!(mode_bits(&entry.path()), 0o600);
    }

    // Order and comments preserved verbatim.
    let claude_after = fs::read_to_string(&claude_path).unwrap();
    assert!(
        claude_after.find("\"z_key\"").unwrap() < claude_after.find("\"a_key\": 1.00").unwrap()
    );
    assert!(claude_after.contains("echo keep"));

    let codex_after = fs::read_to_string(&codex_path).unwrap();
    assert!(codex_after.contains("# Codex top comment"));
    assert!(codex_after.contains("[mcp_servers.alpha]"));

    let ag_after = fs::read_to_string(&ag_path).unwrap();
    assert!(
        ag_after
            .find("\"zeta\": {\"command\": \"/bin/z\"}")
            .unwrap()
            < ag_after
                .find("\"alpha\": {\"command\": \"/bin/a\"}")
                .unwrap()
    );
    assert!(ag_after.contains("\"extra\": \"keep-me\""));

    // Repeat run is a strict no-op: no extra backups, no new ledger lines, no second `claude mcp add`.
    let ledger_lines_before = ledger_text.lines().count();
    let calls_before = env.read_claude_calls().len();
    let out2 = env.run_silt(&["setup", "--yes"], true);
    assert!(out2.status.success());
    assert_eq!(fs::read_to_string(&claude_path).unwrap(), claude_after);
    assert_eq!(fs::read_to_string(&codex_path).unwrap(), codex_after);
    assert_eq!(fs::read_to_string(&ag_path).unwrap(), ag_after);
    assert_eq!(
        fs::read_to_string(safety_dir.join("ledger.jsonl"))
            .unwrap()
            .lines()
            .count(),
        ledger_lines_before
    );
    let calls_after = env.read_claude_calls();
    assert_eq!(calls_after.len(), calls_before + 1);
    assert_eq!(
        calls_after.last().map(String::as_str),
        Some("mcp get siltbed")
    );

    // Unmodified uninstall restores exact original bytes from backup.
    let un1 = env.run_silt(&["setup", "--uninstall", "--yes"], true);
    assert!(un1.status.success());
    assert_eq!(fs::read_to_string(&claude_path).unwrap(), claude_orig);
    assert_eq!(fs::read_to_string(&codex_path).unwrap(), codex_orig);
    assert_eq!(fs::read_to_string(&ag_path).unwrap(), ag_orig);

    // Re-install, then user edits all three files, then uninstall removes only Siltbed entries.
    assert!(env.run_silt(&["setup", "--yes"], true).status.success());

    let claude_edited = fs::read_to_string(&claude_path)
        .unwrap()
        .replace("\"a_key\": 1.00", "\"a_key\": 2.00");
    fs::write(&claude_path, &claude_edited).unwrap();

    let mut codex_edited = fs::read_to_string(&codex_path).unwrap();
    codex_edited.push_str("\n# Added by user after setup\n[custom]\nflag = true\n");
    fs::write(&codex_path, &codex_edited).unwrap();

    let ag_edited = fs::read_to_string(&ag_path)
        .unwrap()
        .replace("\"keep-me\"", "\"user-edited\"");
    fs::write(&ag_path, &ag_edited).unwrap();

    let un2 = env.run_silt(&["setup", "--uninstall", "--yes"], true);
    assert!(un2.status.success());

    let claude_final = fs::read_to_string(&claude_path).unwrap();
    assert!(claude_final.contains("\"a_key\": 2.00"));
    assert!(claude_final.contains("echo keep"));
    assert!(!claude_final.contains("hook session-start"));

    let codex_final = fs::read_to_string(&codex_path).unwrap();
    assert!(codex_final.contains("# Added by user after setup"));
    assert!(codex_final.contains("[custom]"));
    assert!(codex_final.contains("[mcp_servers.alpha]"));
    assert!(!codex_final.contains("siltbed"));
    assert!(!codex_final.contains("hook session-start"));

    let ag_final = fs::read_to_string(&ag_path).unwrap();
    assert!(ag_final.contains("\"user-edited\""));
    assert!(ag_final.contains("\"zeta\": {\"command\": \"/bin/z\"}"));
    assert!(!ag_final.contains("siltbed"));
}

#[test]
fn dry_run_and_non_tty_without_yes_write_nothing() {
    let env = SetupEnv::new("sbm5d");
    env.create_all_client_homes();
    env.install_fake_claude();

    // --dry-run prints plan and writes nothing.
    let dry = env.run_silt(&["setup", "--dry-run"], true);
    let dry_stdout = String::from_utf8_lossy(&dry.stdout);
    assert!(dry.status.success(), "{dry_stdout}");
    assert!(dry_stdout.contains("silt setup plan (install):"));
    assert!(dry_stdout.contains("dry-run: no changes were written."));
    assert!(!env.home.join(".siltbed").exists());
    assert!(!env.home.join(".claude").join("settings.json").exists());
    assert!(!env.home.join(".codex").join("config.toml").exists());
    assert!(!env.home.join(".gemini").join("config").exists());
    // Only read-only `mcp get` may run during dry-run; never `mcp add`.
    assert!(
        env.read_claude_calls()
            .iter()
            .all(|c| c == "mcp get siltbed")
    );

    // Non-TTY without `--yes` prints plan, fails, and writes nothing.
    let no_yes = env.run_silt(&["setup"], true);
    let no_yes_stdout = String::from_utf8_lossy(&no_yes.stdout);
    let no_yes_stderr = String::from_utf8_lossy(&no_yes.stderr);
    assert!(!no_yes.status.success());
    assert!(no_yes_stdout.contains("silt setup plan (install):"));
    assert!(no_yes_stderr.contains("--yes"), "{no_yes_stderr}");
    assert!(!env.home.join(".siltbed").exists());
    assert!(!env.home.join(".claude").join("settings.json").exists());
    assert!(!env.home.join(".codex").join("config.toml").exists());
    assert!(!env.home.join(".gemini").join("config").exists());
    assert!(
        env.read_claude_calls()
            .iter()
            .all(|c| c == "mcp get siltbed")
    );
}

#[test]
fn unreadable_files_and_conflicts_stay_untouched_while_healthy_clients_succeed() {
    let env = SetupEnv::new("sbm5u");
    env.create_all_client_homes();
    env.install_fake_claude();

    // Pre-populate conflicting Claude MCP server entry.
    fs::write(
        env.home.join(".claude_fake_siltbed_cmd"),
        "/usr/local/bin/someone-elses-siltbed\n--serve\n",
    )
    .unwrap();

    // Claude settings.json has comments (unsupported JSON).
    let claude_path = env.home.join(".claude").join("settings.json");
    let claude_bad = "{\n  // JSONC comment\n  \"a\": 1\n}\n";
    fs::write(&claude_path, claude_bad).unwrap();

    // Codex config.toml has invalid UTF-8 bytes.
    let codex_path = env.home.join(".codex").join("config.toml");
    let codex_bad = vec![0xFF, 0xFE, b'x', b'\n'];
    fs::write(&codex_path, &codex_bad).unwrap();

    // Antigravity is clean and should still succeed.
    let out = env.run_silt(&["setup", "--yes"], true);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !out.status.success(),
        "expected failure due to unsupported/conflict:\n{stdout}"
    );
    assert!(stdout.contains("UNSUPPORTED"), "{stdout}");
    assert!(stdout.contains("CONFLICT"), "{stdout}");

    // Bad files are untouched byte-for-byte.
    assert_eq!(fs::read_to_string(&claude_path).unwrap(), claude_bad);
    assert_eq!(fs::read(&codex_path).unwrap(), codex_bad);
    // Conflicting Claude MCP entry was NOT overwritten.
    assert!(
        env.read_claude_calls()
            .iter()
            .all(|c| c == "mcp get siltbed")
    );
    // Healthy Antigravity config WAS created.
    let ag_path = env
        .home
        .join(".gemini")
        .join("config")
        .join("mcp_config.json");
    assert!(ag_path.exists());
    let ag_json: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&ag_path).unwrap()).unwrap();
    assert_eq!(
        ag_json["mcpServers"]["siltbed"]["command"].as_str(),
        Some(env.stable_silt().to_str().unwrap())
    );
}

#[test]
fn symlinked_configs_write_through_to_target_and_preserve_symlinks() {
    let env = SetupEnv::new("sbm5s");
    env.create_all_client_homes();
    env.install_fake_claude();

    let dotfiles = env.tmp.path().join("dotfiles");
    fs::create_dir_all(&dotfiles).unwrap();

    let real_claude = dotfiles.join("claude-settings.json");
    let claude_orig = "{\n  \"theme\": \"dark\"\n}\n";
    fs::write(&real_claude, claude_orig).unwrap();
    fs::set_permissions(&real_claude, fs::Permissions::from_mode(0o644)).unwrap();
    let link_claude = env.home.join(".claude").join("settings.json");
    symlink(&real_claude, &link_claude).unwrap();

    let real_codex = dotfiles.join("codex.toml");
    let codex_orig = "# symlinked codex\nmodel = \"gpt-5\"\n";
    fs::write(&real_codex, codex_orig).unwrap();
    let link_codex = env.home.join(".codex").join("config.toml");
    symlink(&real_codex, &link_codex).unwrap();

    // Broken symlink for Antigravity must be refused and left alone.
    let ag_cfg_dir = env.home.join(".gemini").join("config");
    fs::create_dir_all(&ag_cfg_dir).unwrap();
    let broken_ag_link = ag_cfg_dir.join("mcp_config.json");
    symlink(dotfiles.join("missing.json"), &broken_ag_link).unwrap();

    let out = env.run_silt(&["setup", "--yes"], true);
    let stdout = String::from_utf8_lossy(&out.stdout);
    // Fails overall because of broken Antigravity symlink, while Claude & Codex succeed.
    assert!(!out.status.success(), "{stdout}");
    assert!(stdout.contains("broken or unreadable symlink"), "{stdout}");

    assert!(
        fs::symlink_metadata(&link_claude)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(
        fs::symlink_metadata(&link_codex)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(
        fs::symlink_metadata(&broken_ag_link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(!dotfiles.join("missing.json").exists());
    assert_eq!(mode_bits(&real_claude), 0o644);

    assert!(
        fs::read_to_string(&real_claude)
            .unwrap()
            .contains("hook session-start")
    );
    assert!(
        fs::read_to_string(&real_codex)
            .unwrap()
            .contains("[mcp_servers.siltbed]")
    );

    // Uninstall restores real targets while keeping symlinks intact.
    let un = env.run_silt(
        &[
            "setup",
            "--client",
            "claude_code",
            "--client",
            "codex",
            "--uninstall",
            "--yes",
        ],
        true,
    );
    assert!(un.status.success());
    assert!(
        fs::symlink_metadata(&link_claude)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(
        fs::symlink_metadata(&link_codex)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read_to_string(&real_claude).unwrap(), claude_orig);
    assert_eq!(fs::read_to_string(&real_codex).unwrap(), codex_orig);
}

#[test]
fn special_characters_in_home_path_execute_cleanly_under_posix_sh() {
    let base = tempfile::Builder::new()
        .prefix("sbm5q")
        .tempdir_in("/tmp")
        .unwrap();
    // Path containing space, single quote, double quote, and `$VAR`.
    let weird_home = base.path().join("my 'dir' \"x\" $UNSET");
    fs::create_dir_all(weird_home.join(".claude")).unwrap();
    fs::create_dir_all(weird_home.join(".codex")).unwrap();

    let out = Command::new(silt_bin())
        .args(["setup", "--yes"])
        .env_clear()
        .env("HOME", &weird_home)
        .env("PATH", "/nonexistent-empty-path")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "setup failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    // Replace `<root>/bin/silt` with a tiny probe script that records its exact argv,
    // then run the configured hook commands verbatim through `/bin/sh -c`.
    let probe_out = base.path().join("argv.txt");
    let probe_script = base.path().join("probe_silt.sh");
    write_executable(
        &probe_script,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\n",
            probe_out.display()
        ),
    );
    let stable_silt = weird_home.join(".siltbed").join("bin").join("silt");
    fs::remove_file(&stable_silt).unwrap();
    symlink(&probe_script, &stable_silt).unwrap();

    // Check Claude hook command verbatim via `/bin/sh -c`.
    let claude_json: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(weird_home.join(".claude").join("settings.json")).unwrap(),
    )
    .unwrap();
    let claude_cmd = claude_json["hooks"]["SessionStart"][0]["hooks"][0]["command"]
        .as_str()
        .unwrap();
    let sh_claude = Command::new("/bin/sh")
        .args(["-c", claude_cmd])
        .env("UNSET", "MUST_NOT_EXPAND")
        .status()
        .unwrap();
    assert!(sh_claude.success());
    assert_eq!(
        fs::read_to_string(&probe_out).unwrap(),
        "hook\nsession-start\n--client\nclaude_code\n"
    );

    // Check Codex hook command verbatim via `/bin/sh -c`.
    let codex_doc: toml_edit::DocumentMut =
        fs::read_to_string(weird_home.join(".codex").join("config.toml"))
            .unwrap()
            .parse()
            .unwrap();
    let codex_cmd = codex_doc["hooks"]["SessionStart"]
        .as_array_of_tables()
        .unwrap()
        .get(0)
        .unwrap()
        .get("hooks")
        .unwrap()
        .as_array()
        .unwrap()
        .get(0)
        .unwrap()
        .as_inline_table()
        .unwrap()
        .get("command")
        .unwrap()
        .as_str()
        .unwrap();
    let sh_codex = Command::new("/bin/sh")
        .args(["-c", codex_cmd])
        .env("UNSET", "MUST_NOT_EXPAND")
        .status()
        .unwrap();
    assert!(sh_codex.success());
    assert_eq!(
        fs::read_to_string(&probe_out).unwrap(),
        "hook\nsession-start\n--client\ncodex\n"
    );
}

#[test]
fn missing_claude_prints_manual_command_and_custom_siltbed_home_is_rejected() {
    let env = SetupEnv::new("sbm5m");
    env.create_all_client_homes();

    // Missing `claude` on PATH prints manual command while still succeeding for settings.json.
    let out = env.run_silt(&["setup", "--client", "claude_code", "--yes"], false);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{stdout}");
    assert!(stdout.contains("`claude` not found on PATH"), "{stdout}");
    assert!(
        stdout.contains("claude mcp add --scope user siltbed -- "),
        "{stdout}"
    );
    assert!(env.home.join(".claude").join("settings.json").exists());

    // Custom `SILTBED_HOME` outside `$HOME/.siltbed` is rejected with zero writes.
    let custom_root = env.tmp.path().join("elsewhere");
    let rejected = Command::new(silt_bin())
        .args(["setup", "--client", "codex", "--yes"])
        .env_clear()
        .env("HOME", &env.home)
        .env(SILTBED_HOME_ENV, &custom_root)
        .output()
        .unwrap();
    assert!(!rejected.status.success());
    let stderr = String::from_utf8_lossy(&rejected.stderr);
    assert!(stderr.contains(SILTBED_HOME_ENV), "{stderr}");
    assert!(!custom_root.exists());
    assert!(!env.home.join(".codex").join("config.toml").exists());
}

#[test]
fn doctor_detects_broken_symlink_and_store_backup_rotation_ignores_file_safety() {
    let env = SetupEnv::new("sbm5b");
    env.create_all_client_homes();
    env.install_fake_claude();

    // Seed an existing config so `file_safety/` contains both a `.bak` and `ledger.jsonl`.
    let ag_dir = env.home.join(".gemini").join("config");
    fs::create_dir_all(&ag_dir).unwrap();
    fs::write(ag_dir.join("mcp_config.json"), "{}\n").unwrap();

    assert!(env.run_silt(&["setup", "--yes"], true).status.success());

    let safety_dir = env.paths().backups_dir().join("file_safety");
    assert!(safety_dir.is_dir());
    let safety_entries_before: Vec<String> = fs::read_dir(&safety_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    assert!(safety_entries_before.len() >= 2);

    // Verify `siltbed-store` backup enumeration & rotation ignore `backups/file_safety/`.
    let paths = env.paths();
    let store = TruthStore::open_or_init(&paths).unwrap();
    let _ = create_backup(&store, &paths, 1_700_000_001_000).unwrap();
    let _ = create_backup(&store, &paths, 1_700_000_002_000).unwrap();
    let listed = list_backups(&paths).unwrap();
    assert_eq!(listed.len(), 2);
    assert!(listed.iter().all(|b| b.file_name.starts_with("store-")));

    let rot = rotate_backups(&paths, 1).unwrap();
    assert_eq!(rot.kept.len(), 1);
    assert_eq!(rot.deleted.len(), 1);
    let safety_entries_after: Vec<String> = fs::read_dir(&safety_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    assert_eq!(safety_entries_after, safety_entries_before);

    // Break `<root>/bin/silt` symlink and verify `silt doctor` reports failure read-only.
    let stable = env.stable_silt();
    fs::remove_file(&stable).unwrap();
    symlink(env.tmp.path().join("deleted-silt-bin"), &stable).unwrap();

    let doc = env.run_silt(&["doctor"], true);
    let doc_stdout = String::from_utf8_lossy(&doc.stdout);
    assert!(
        !doc.status.success(),
        "doctor should fail on broken symlink:\n{doc_stdout}"
    );
    assert!(
        doc_stdout.contains("broken or not executable"),
        "{doc_stdout}"
    );
    assert!(
        doc_stdout.contains("configured command not runnable"),
        "{doc_stdout}"
    );
}

#[test]
fn stable_path_conflict_skips_all_client_writes_and_fails() {
    let env = SetupEnv::new("sbm5c");
    env.create_all_client_homes();
    env.install_fake_claude();

    // Place a non-executable regular file at `<root>/bin/silt`.
    let bin_dir = env.home.join(".siltbed").join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let stable = env.stable_silt();
    fs::write(&stable, b"not-an-executable").unwrap();
    fs::set_permissions(&stable, fs::Permissions::from_mode(0o644)).unwrap();

    // Dry-run must report the conflict, show clients as skipped with reason, and fail.
    let dry = env.run_silt(&["setup", "--dry-run"], true);
    let dry_stdout = String::from_utf8_lossy(&dry.stdout);
    assert!(
        !dry.status.success(),
        "dry-run should fail on stable path conflict:\n{dry_stdout}"
    );
    assert!(dry_stdout.contains("CONFLICT"), "{dry_stdout}");
    assert!(
        dry_stdout.contains("skip"),
        "expected skipped client entries in dry-run plan:\n{dry_stdout}"
    );

    // Real install must also fail and write NO client config and run NO `claude mcp add`.
    let out = env.run_silt(&["setup", "--yes"], true);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "setup should fail on stable path conflict:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        !env.home.join(".claude").join("settings.json").exists(),
        "claude settings.json should not be written on stable path conflict"
    );
    assert!(
        !env.home.join(".codex").join("config.toml").exists(),
        "codex config.toml should not be written on stable path conflict"
    );
    assert!(
        !env.home
            .join(".gemini")
            .join("config")
            .join("mcp_config.json")
            .exists(),
        "antigravity mcp_config.json should not be written on stable path conflict"
    );
    assert!(
        env.read_claude_calls()
            .iter()
            .all(|c| !c.starts_with("mcp add")),
        "claude mcp add must not run on stable path conflict: {:?}",
        env.read_claude_calls()
    );
}

#[test]
fn claude_mcp_modified_with_env_is_preserved_on_install_and_not_removed_on_uninstall() {
    let env = SetupEnv::new("sbm5v");
    fs::create_dir_all(env.home.join(".claude")).unwrap();

    let script = format!(
        r#"#!/bin/sh
set -eu
LOG="{log}"
printf '%s\n' "$*" >> "$LOG"
OUT_FILE="$HOME/.claude_fake_get_out"
RC_FILE="$HOME/.claude_fake_get_rc"

if [ "$#" -ge 3 ] && [ "$1" = "mcp" ] && [ "$2" = "get" ] && [ "$3" = "siltbed" ]; then
  RC=1
  if [ -f "$RC_FILE" ]; then
    RC="$(cat "$RC_FILE")"
  fi
  if [ -f "$OUT_FILE" ]; then
    cat "$OUT_FILE"
  else
    printf 'No MCP server named "siltbed".\n' >&2
  fi
  exit "$RC"
fi

if [ "$#" -ge 6 ] && [ "$1" = "mcp" ] && [ "$2" = "add" ]; then
  shift 6
  BIN="$1"
  shift
  printf 'siltbed:\n  Scope: User config (available in all your projects)\n  Status: - Not checked (folder not trusted; run `claude` here)\n  Type: stdio\n  Command: %s\n  Args: %s\n\nTo remove this server, run: claude mcp remove siltbed -s user\n' "$BIN" "$*" > "$OUT_FILE"
  printf '0\n' > "$RC_FILE"
  exit 0
fi

if [ "$#" -ge 4 ] && [ "$1" = "mcp" ] && [ "$2" = "remove" ]; then
  rm -f "$OUT_FILE" "$RC_FILE"
  exit 0
fi

printf 'unexpected args: %s\n' "$*" >&2
exit 2
"#,
        log = env.claude_log.display()
    );
    write_executable(&env.fake_bin.join("claude"), &script);

    // Install normally.
    let install_out = env.run_silt(&["setup", "--client", "claude_code", "--yes"], true);
    assert!(
        install_out.status.success(),
        "install failed:\n{}\n{}",
        String::from_utf8_lossy(&install_out.stdout),
        String::from_utf8_lossy(&install_out.stderr)
    );

    // User adds custom Environment to the siltbed MCP server while keeping Command & Args identical.
    let stable_str = env.stable_silt().to_string_lossy().to_string();
    let secret_val = "siltbed-test-secret-env-value-991";
    let with_env = format!(
        "siltbed:\n  Scope: User config (available in all your projects)\n  Status: - Not checked (folder not trusted; run `claude` here)\n  Type: stdio\n  Command: {stable_str}\n  Args: mcp --client claude_code\n  Environment:\n    CUSTOM_SECRET={secret_val}\n\nTo remove this server, run: claude mcp remove siltbed -s user\n"
    );
    fs::write(env.home.join(".claude_fake_get_out"), &with_env).unwrap();

    // Repeat install sees same command + extra settings -> already configured, zero changes, no secret leaked.
    let calls_before_reinstall = env.read_claude_calls().len();
    let reinstall = env.run_silt(&["setup", "--client", "claude_code", "--yes"], true);
    let reinstall_stdout = String::from_utf8_lossy(&reinstall.stdout);
    let reinstall_stderr = String::from_utf8_lossy(&reinstall.stderr);
    assert!(
        reinstall.status.success(),
        "reinstall should succeed as already configured:\nstdout:\n{reinstall_stdout}\nstderr:\n{reinstall_stderr}"
    );
    assert!(!reinstall_stdout.contains(secret_val));
    assert!(!reinstall_stderr.contains(secret_val));
    assert!(
        env.read_claude_calls()[calls_before_reinstall..]
            .iter()
            .all(|c| c == "mcp get siltbed")
    );

    // Uninstall must NOT call `claude mcp remove`, must report modification + manual command, and never leak env values.
    let calls_before_un = env.read_claude_calls().len();
    let un = env.run_silt(
        &["setup", "--client", "claude_code", "--uninstall", "--yes"],
        true,
    );
    let un_stdout = String::from_utf8_lossy(&un.stdout);
    let un_stderr = String::from_utf8_lossy(&un.stderr);
    assert!(
        !un.status.success(),
        "uninstall should fail when Claude MCP entry was modified:\nstdout:\n{un_stdout}\nstderr:\n{un_stderr}"
    );
    assert!(
        env.read_claude_calls()[calls_before_un..]
            .iter()
            .all(|c| !c.starts_with("mcp remove")),
        "claude mcp remove must NOT be called for modified entry: {:?}",
        &env.read_claude_calls()[calls_before_un..]
    );
    assert!(
        un_stdout.contains("claude mcp remove --scope user siltbed"),
        "expected manual remove command in output:\n{un_stdout}"
    );
    assert!(!un_stdout.contains(secret_val));
    assert!(!un_stderr.contains(secret_val));
}

#[test]
fn codex_repair_install_intermediate_backup_does_not_reintroduce_mcp_on_uninstall() {
    let env = SetupEnv::new("sbm5i");
    fs::create_dir_all(env.home.join(".codex")).unwrap();

    let codex_path = env.home.join(".codex").join("config.toml");
    let orig = "# user codex config\nmodel = \"o3\"\n";
    fs::write(&codex_path, orig).unwrap();

    // 1. Initial install.
    let out1 = env.run_silt(&["setup", "--client", "codex", "--yes"], false);
    assert!(out1.status.success());

    // 2. User manually deletes only the [[hooks.SessionStart]] section, leaving [mcp_servers.siltbed].
    let installed = fs::read_to_string(&codex_path).unwrap();
    let hook_pos = installed
        .find("[[hooks.SessionStart]]")
        .expect("SessionStart hook present");
    let without_hook = installed[..hook_pos].to_string();
    assert!(without_hook.contains("[mcp_servers.siltbed]"));
    fs::write(&codex_path, &without_hook).unwrap();

    // 3. Re-run setup to repair (backs up intermediate file that still has [mcp_servers.siltbed]).
    let out2 = env.run_silt(&["setup", "--client", "codex", "--yes"], false);
    assert!(out2.status.success());

    // 4. Uninstall must NOT restore the intermediate backup containing [mcp_servers.siltbed].
    let un = env.run_silt(
        &["setup", "--client", "codex", "--uninstall", "--yes"],
        false,
    );
    assert!(
        un.status.success(),
        "uninstall failed:\n{}\n{}",
        String::from_utf8_lossy(&un.stdout),
        String::from_utf8_lossy(&un.stderr)
    );

    let after = fs::read_to_string(&codex_path).unwrap();
    assert!(after.contains("# user codex config"), "{after}");
    assert!(after.contains("model = \"o3\""), "{after}");
    assert!(
        !after.contains("mcp_servers.siltbed") && !after.contains("siltbed"),
        "intermediate backup reintroduced Siltbed MCP:\n{after}"
    );
    assert!(
        !after.contains("SessionStart"),
        "SessionStart hook remained:\n{after}"
    );
}

#[test]
fn stable_path_runtime_update_failure_skips_client_writes_and_uninstall_is_unaffected() {
    let env = SetupEnv::new("sbm5r");
    env.create_all_client_homes();
    env.install_fake_claude();

    // Case 1: `<root>/bin` is a regular file (so `read_symlink_snapshot` sees Absent,
    // planning Create, and `apply_symlink_plan` fails at runtime when ensuring `bin/`).
    fs::create_dir_all(env.home.join(".siltbed")).unwrap();
    fs::write(env.home.join(".siltbed").join("bin"), b"not-a-dir").unwrap();

    let out = env.run_silt(&["setup", "--yes"], true);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "setup must fail when stable symlink update fails at runtime:\n{stderr}"
    );
    assert!(
        !env.home.join(".claude").join("settings.json").exists(),
        "claude settings.json must not be written when symlink update fails"
    );
    assert!(
        !env.home.join(".codex").join("config.toml").exists(),
        "codex config.toml must not be written when symlink update fails"
    );
    assert!(
        !env.home
            .join(".gemini")
            .join("config")
            .join("mcp_config.json")
            .exists(),
        "antigravity mcp_config.json must not be written when symlink update fails"
    );
    assert!(
        env.read_claude_calls()
            .iter()
            .all(|c| !c.starts_with("mcp add")),
        "claude mcp add must not run when symlink update fails: {:?}",
        env.read_claude_calls()
    );

    // Case 2: Install cleanly, replace `<root>/bin/silt` with a non-symlink file,
    // and verify uninstall is unaffected.
    fs::remove_file(env.home.join(".siltbed").join("bin")).unwrap();
    assert!(env.run_silt(&["setup", "--yes"], true).status.success());

    let stable = env.stable_silt();
    fs::remove_file(&stable).unwrap();
    fs::write(&stable, b"regular-file-conflict").unwrap();

    let un = env.run_silt(&["setup", "--uninstall", "--yes"], true);
    assert!(
        un.status.success(),
        "uninstall must not be blocked by stable path conflict:\n{}\n{}",
        String::from_utf8_lossy(&un.stdout),
        String::from_utf8_lossy(&un.stderr)
    );
    assert!(!env.home.join(".claude").join("settings.json").exists());
    assert!(!env.home.join(".codex").join("config.toml").exists());
    assert!(
        !env.home
            .join(".gemini")
            .join("config")
            .join("mcp_config.json")
            .exists()
    );
    // The conflicting regular file at `<root>/bin/silt` is untouched by uninstall.
    assert_eq!(fs::read(&stable).unwrap(), b"regular-file-conflict");
}

#[test]
fn claude_mcp_nonzero_error_unrecognized_output_and_recheck_before_remove() {
    let env = SetupEnv::new("sbm5x");
    fs::create_dir_all(env.home.join(".claude")).unwrap();

    // 1. Non-zero exit WITHOUT "No MCP server named" must be treated as Error, NOT Absent.
    let err_script = format!(
        r#"#!/bin/sh
set -eu
printf '%s\n' "$*" >> "{log}"
if [ "$1" = "mcp" ] && [ "$2" = "get" ]; then
  printf 'fatal: config file locked\n' >&2
  exit 1
fi
exit 0
"#,
        log = env.claude_log.display()
    );
    write_executable(&env.fake_bin.join("claude"), &err_script);

    let err_out = env.run_silt(&["setup", "--client", "claude_code", "--yes"], true);
    let err_stdout = String::from_utf8_lossy(&err_out.stdout);
    assert!(
        !err_out.status.success(),
        "non-zero exit without 'No MCP server named' must fail:\n{err_stdout}"
    );
    assert!(err_stdout.contains("ERROR:"), "{err_stdout}");
    assert!(
        env.read_claude_calls()
            .iter()
            .all(|c| !c.starts_with("mcp add")),
        "claude mcp add must not run on get error: {:?}",
        env.read_claude_calls()
    );

    // 2. Unrecognized exit-0 output on uninstall must NOT remove and must show manual command.
    let unrec_script = format!(
        r#"#!/bin/sh
set -eu
printf '%s\n' "$*" >> "{log}"
if [ "$1" = "mcp" ] && [ "$2" = "get" ]; then
  printf 'unrecognized-v3-output\n'
  exit 0
fi
exit 0
"#,
        log = env.claude_log.display()
    );
    write_executable(&env.fake_bin.join("claude"), &unrec_script);
    let calls_before_unrec = env.read_claude_calls().len();
    let unrec_out = env.run_silt(
        &["setup", "--client", "claude_code", "--uninstall", "--yes"],
        true,
    );
    let unrec_stdout = String::from_utf8_lossy(&unrec_out.stdout);
    assert!(!unrec_out.status.success(), "{unrec_stdout}");
    assert!(
        unrec_stdout.contains("claude mcp remove --scope user siltbed"),
        "{unrec_stdout}"
    );
    assert!(
        env.read_claude_calls()[calls_before_unrec..]
            .iter()
            .all(|c| !c.starts_with("mcp remove"))
    );

    // 3. Re-check right before remove: initial plan (1st) and locked re-plan (2nd) see exact
    //    match, then pre-remove re-check (3rd) sees newly added Environment -> `claude mcp remove`
    //    must NOT run.
    let stable_str = env.stable_silt().to_string_lossy().to_string();
    let racy_script = format!(
        r#"#!/bin/sh
set -eu
printf '%s\n' "$*" >> "{log}"
CNT_FILE="$HOME/.claude_get_count"
if [ "$1" = "mcp" ] && [ "$2" = "get" ]; then
  N=0
  if [ -f "$CNT_FILE" ]; then
    N="$(cat "$CNT_FILE")"
  fi
  N=$((N + 1))
  printf '%s\n' "$N" > "$CNT_FILE"
  if [ "$N" -le 2 ]; then
    printf 'siltbed:\n  Scope: User config (available in all your projects)\n  Status: - Not checked\n  Type: stdio\n  Command: %s\n  Args: mcp --client claude_code\n\nTo remove this server, run: claude mcp remove siltbed -s user\n' "{stable}"
  else
    printf 'siltbed:\n  Scope: User config (available in all your projects)\n  Status: - Not checked\n  Type: stdio\n  Command: %s\n  Args: mcp --client claude_code\n  Environment:\n    API_KEY=do-not-print-me-777\n\nTo remove this server, run: claude mcp remove siltbed -s user\n' "{stable}"
  fi
  exit 0
fi
exit 0
"#,
        log = env.claude_log.display(),
        stable = stable_str
    );
    write_executable(&env.fake_bin.join("claude"), &racy_script);
    let calls_before_race = env.read_claude_calls().len();
    let race_out = env.run_silt(
        &["setup", "--client", "claude_code", "--uninstall", "--yes"],
        true,
    );
    let race_stdout = String::from_utf8_lossy(&race_out.stdout);
    let race_stderr = String::from_utf8_lossy(&race_out.stderr);
    assert!(
        !race_out.status.success(),
        "uninstall must fail when pre-remove re-check detects modification:\nstdout:\n{race_stdout}\nstderr:\n{race_stderr}"
    );
    let race_calls = &env.read_claude_calls()[calls_before_race..];
    assert_eq!(
        race_calls,
        &[
            "mcp get siltbed".to_string(),
            "mcp get siltbed".to_string(),
            "mcp get siltbed".to_string(),
        ],
        "expected initial plan, locked re-plan, and pre-remove re-check `mcp get` calls and no `mcp remove`"
    );
    assert!(
        race_stderr.contains("claude mcp remove --scope user siltbed"),
        "{race_stderr}"
    );
    assert!(!race_stdout.contains("do-not-print-me-777"));
    assert!(!race_stderr.contains("do-not-print-me-777"));
}

#[test]
fn antigravity_empty_and_whitespace_mcp_config_install_and_uninstall_restore_verbatim() {
    for (suffix, initial) in [("0b", b"".as_slice()), ("ws", b"   \n\t\r\n ".as_slice())] {
        let env = SetupEnv::new(&format!("sb7{suffix}"));
        let agy_cfg = env
            .home
            .join(".gemini")
            .join("config")
            .join("mcp_config.json");
        fs::create_dir_all(agy_cfg.parent().unwrap()).unwrap();
        fs::write(&agy_cfg, initial).unwrap();

        // `silt doctor` accepts empty/whitespace mcp_config.json before setup.
        let doc_before = env.run_silt(&["doctor"], true);
        assert!(
            doc_before.status.success(),
            "doctor before setup failed ({suffix}):\n{}",
            String::from_utf8_lossy(&doc_before.stdout)
        );

        // Install succeeds and writes valid JSON containing `mcpServers.siltbed`.
        let install = env.run_silt(&["setup", "--client", "antigravity", "--yes"], true);
        assert!(
            install.status.success(),
            "install failed ({suffix}):\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&install.stdout),
            String::from_utf8_lossy(&install.stderr)
        );
        let installed_text = fs::read_to_string(&agy_cfg).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&installed_text).unwrap();
        assert_eq!(
            parsed["mcpServers"]["siltbed"]["command"],
            env.stable_silt().to_string_lossy().as_ref()
        );

        // Uninstall restores the exact original bytes (0 bytes or original whitespace).
        let uninstall = env.run_silt(
            &["setup", "--client", "antigravity", "--uninstall", "--yes"],
            true,
        );
        assert!(
            uninstall.status.success(),
            "uninstall failed ({suffix}):\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&uninstall.stdout),
            String::from_utf8_lossy(&uninstall.stderr)
        );
        assert!(
            agy_cfg.exists(),
            "original file should be restored, not deleted"
        );
        assert_eq!(
            fs::read(&agy_cfg).unwrap(),
            initial,
            "uninstall did not restore verbatim bytes for {suffix}"
        );

        // `silt doctor` still passes after uninstall.
        let doc_after = env.run_silt(&["doctor"], true);
        assert!(
            doc_after.status.success(),
            "doctor after uninstall failed ({suffix}):\n{}",
            String::from_utf8_lossy(&doc_after.stdout)
        );
    }
}
