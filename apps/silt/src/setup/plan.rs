//! Pure planning layer for `silt setup`: computes before/after file contents
//! and actions from read-only snapshots without touching the filesystem.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use clap::ValueEnum;
use siltbed_core::hash::sha256_hex;
use siltbed_core::model::AgentAccessMode;

use super::autostart::AutostartAction;
use super::codex::{CodexEditResult, edit_codex_config_install, edit_codex_config_uninstall};
use super::json_edit::{
    JsonEditResult, edit_antigravity_mcp_install, edit_antigravity_mcp_uninstall,
    edit_claude_settings_install, edit_claude_settings_uninstall,
};
use super::program::{PathSiltStatus, ProgramAction};
use super::shell::{
    format_hook_command, format_manual_claude_mcp_add, format_manual_claude_mcp_remove, shell_quote,
};

/// Supported AI coding clients for `silt setup`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, ValueEnum)]
pub enum ClientTarget {
    #[value(name = "claude_code", alias = "claude", alias = "claude-code")]
    ClaudeCode,
    #[value(name = "codex")]
    Codex,
    #[value(name = "antigravity")]
    Antigravity,
}

impl ClientTarget {
    pub const fn all() -> [Self; 3] {
        [Self::ClaudeCode, Self::Codex, Self::Antigravity]
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude_code",
            Self::Codex => "codex",
            Self::Antigravity => "antigravity",
        }
    }

    pub fn home_dir(self, user_home: &Path) -> PathBuf {
        match self {
            Self::ClaudeCode => user_home.join(".claude"),
            Self::Codex => user_home.join(".codex"),
            Self::Antigravity => user_home.join(".gemini"),
        }
    }

    pub fn config_path(self, user_home: &Path) -> PathBuf {
        match self {
            Self::ClaudeCode => user_home.join(".claude").join("settings.json"),
            Self::Codex => user_home.join(".codex").join("config.toml"),
            Self::Antigravity => user_home
                .join(".gemini")
                .join("config")
                .join("mcp_config.json"),
        }
    }
}

/// Whether `silt setup` is installing or uninstalling client integrations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupMode {
    Install,
    Uninstall,
}

/// Read-only snapshot of a client config file taken during planning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileSnapshot {
    Absent,
    Present {
        bytes: Vec<u8>,
        sha256: String,
        mode: Option<u32>,
        effective_path: PathBuf,
        is_symlink: bool,
    },
    Unreadable(String),
}

/// Information from the most recent `install` ledger record for a file, if any.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LastInstallRecord {
    pub before_existed: bool,
    pub before_sha256: Option<String>,
    pub after_sha256: String,
    /// Original pre-install bytes loaded and verified against `before_sha256`.
    pub backup_bytes: Option<Vec<u8>>,
}

/// Planned operation for one client config file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FilePlanAction {
    NoChange {
        reason: &'static str,
    },
    Create {
        new_bytes: Vec<u8>,
        after_sha256: String,
        summary: String,
    },
    Modify {
        before_sha256: String,
        new_bytes: Vec<u8>,
        after_sha256: String,
        mode: Option<u32>,
        summary: String,
    },
    RestoreBackup {
        before_sha256: String,
        backup_bytes: Vec<u8>,
        after_sha256: String,
        mode: Option<u32>,
        summary: String,
    },
    RemoveCreatedFile {
        before_sha256: String,
        mode: Option<u32>,
        summary: String,
    },
    Skipped {
        reason: String,
    },
    Conflict {
        reason: String,
    },
    Unsupported {
        reason: String,
    },
}

impl FilePlanAction {
    pub const fn requires_write(&self) -> bool {
        matches!(
            self,
            Self::Create { .. }
                | Self::Modify { .. }
                | Self::RestoreBackup { .. }
                | Self::RemoveCreatedFile { .. }
        )
    }

    pub const fn is_problem(&self) -> bool {
        matches!(self, Self::Conflict { .. } | Self::Unsupported { .. })
    }
}

/// Planned file change bound to both logical and symlink-resolved paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedFile {
    pub client: ClientTarget,
    pub logical_path: PathBuf,
    pub effective_path: PathBuf,
    pub is_symlink: bool,
    pub action: FilePlanAction,
}

/// Result of probing `claude mcp get siltbed` during planning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaudeMcpProbe {
    CliNotFound,
    Absent,
    MatchesExact,
    ModifiedSameCommand { detail: String },
    Conflict { detail: String },
    Error { detail: String },
}

/// Planned action for Claude Code's user-scoped MCP entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaudeMcpAction {
    NoChange {
        reason: &'static str,
    },
    Add {
        silt_bin: String,
    },
    Remove {
        silt_bin: String,
    },
    Skipped {
        reason: String,
    },
    ManualRequired {
        command: String,
    },
    Conflict {
        detail: String,
        manual_command: Option<String>,
    },
    Error {
        detail: String,
    },
}

impl ClaudeMcpAction {
    pub const fn requires_write(&self) -> bool {
        matches!(self, Self::Add { .. } | Self::Remove { .. })
    }

    pub const fn is_problem(&self) -> bool {
        matches!(self, Self::Conflict { .. } | Self::Error { .. })
    }
}

/// Read-only snapshot of `<root>/bin/silt`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SymlinkSnapshot {
    Absent,
    Symlink { target: PathBuf },
    SameFile,
    NonSymlink,
}

/// Planned action for `<root>/bin/silt`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SymlinkAction {
    NoChange,
    Create {
        link_path: PathBuf,
        target_exe: PathBuf,
    },
    Update {
        link_path: PathBuf,
        old_target: PathBuf,
        target_exe: PathBuf,
    },
    Conflict {
        link_path: PathBuf,
        reason: String,
    },
}

impl SymlinkAction {
    pub const fn requires_write(&self) -> bool {
        matches!(self, Self::Create { .. } | Self::Update { .. })
    }

    pub const fn is_problem(&self) -> bool {
        matches!(self, Self::Conflict { .. })
    }
}

/// Planned agent access policy update during `silt setup` (§3.5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccessPolicyPlanAction {
    NoChange {
        current: AgentAccessMode,
    },
    Set {
        from: Option<AgentAccessMode>,
        to: AgentAccessMode,
        is_relaxing: bool,
    },
}

impl AccessPolicyPlanAction {
    pub const fn requires_write(&self) -> bool {
        matches!(self, Self::Set { .. })
    }

    pub const fn effective_mode(&self) -> AgentAccessMode {
        match self {
            Self::NoChange { current } => *current,
            Self::Set { to, .. } => *to,
        }
    }
}

/// Complete setup plan across program installation, `<root>/bin/silt`, access policy, clients, and autostart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupPlan {
    pub mode: SetupMode,
    pub access_policy: AccessPolicyPlanAction,
    pub program: ProgramAction,
    pub debug_build_warning: bool,
    pub symlink: SymlinkAction,
    pub path_silt: PathSiltStatus,
    pub skipped_clients: Vec<(ClientTarget, PathBuf)>,
    pub files: Vec<PlannedFile>,
    pub claude_mcp: Option<ClaudeMcpAction>,
    pub autostart: AutostartAction,
    pub remind_codex_hooks: bool,
}

impl SetupPlan {
    pub fn has_writes(&self) -> bool {
        self.access_policy.requires_write()
            || self.program.requires_write()
            || self.symlink.requires_write()
            || self.files.iter().any(|f| f.action.requires_write())
            || self
                .claude_mcp
                .as_ref()
                .is_some_and(ClaudeMcpAction::requires_write)
            || self.autostart.requires_write()
    }

    pub fn has_problems(&self) -> bool {
        self.program.is_problem()
            || self.symlink.is_problem()
            || self.files.iter().any(|f| f.action.is_problem())
            || self
                .claude_mcp
                .as_ref()
                .is_some_and(ClaudeMcpAction::is_problem)
            || self.autostart.is_problem()
    }
}

/// Purely plan `<root>/bin/silt` symlink creation or update.
pub fn plan_symlink(
    mode: SetupMode,
    link_path: PathBuf,
    target_exe: PathBuf,
    snapshot: &SymlinkSnapshot,
) -> SymlinkAction {
    if mode == SetupMode::Uninstall {
        return SymlinkAction::NoChange;
    }
    match snapshot {
        SymlinkSnapshot::Absent => SymlinkAction::Create {
            link_path,
            target_exe,
        },
        SymlinkSnapshot::SameFile => SymlinkAction::NoChange,
        SymlinkSnapshot::Symlink { target } => {
            if target == &target_exe {
                SymlinkAction::NoChange
            } else {
                SymlinkAction::Update {
                    link_path,
                    old_target: target.clone(),
                    target_exe,
                }
            }
        }
        SymlinkSnapshot::NonSymlink => SymlinkAction::Conflict {
            link_path,
            reason: String::from("existing path is not a symlink to the current executable"),
        },
    }
}

/// Purely plan Claude Code's user-scoped MCP CLI action.
pub fn plan_claude_mcp(mode: SetupMode, silt_bin: &str, probe: &ClaudeMcpProbe) -> ClaudeMcpAction {
    match (mode, probe) {
        (SetupMode::Install, ClaudeMcpProbe::CliNotFound) => ClaudeMcpAction::ManualRequired {
            command: format_manual_claude_mcp_add(silt_bin),
        },
        (SetupMode::Uninstall, ClaudeMcpProbe::CliNotFound) => ClaudeMcpAction::ManualRequired {
            command: format_manual_claude_mcp_remove().to_string(),
        },
        (SetupMode::Install, ClaudeMcpProbe::Absent) => ClaudeMcpAction::Add {
            silt_bin: silt_bin.to_string(),
        },
        (SetupMode::Install, ClaudeMcpProbe::MatchesExact) => ClaudeMcpAction::NoChange {
            reason: "already configured",
        },
        (SetupMode::Install, ClaudeMcpProbe::ModifiedSameCommand { .. }) => {
            ClaudeMcpAction::NoChange {
                reason: "already configured (with custom settings)",
            }
        }
        (SetupMode::Uninstall, ClaudeMcpProbe::Absent) => ClaudeMcpAction::NoChange {
            reason: "already absent",
        },
        (SetupMode::Uninstall, ClaudeMcpProbe::MatchesExact) => ClaudeMcpAction::Remove {
            silt_bin: silt_bin.to_string(),
        },
        (SetupMode::Uninstall, ClaudeMcpProbe::ModifiedSameCommand { detail }) => {
            ClaudeMcpAction::Conflict {
                detail: detail.clone(),
                manual_command: Some(format_manual_claude_mcp_remove().to_string()),
            }
        }
        (SetupMode::Install, ClaudeMcpProbe::Conflict { detail }) => ClaudeMcpAction::Conflict {
            detail: detail.clone(),
            manual_command: None,
        },
        (SetupMode::Uninstall, ClaudeMcpProbe::Conflict { detail }) => ClaudeMcpAction::Conflict {
            detail: detail.clone(),
            manual_command: Some(format_manual_claude_mcp_remove().to_string()),
        },
        (_, ClaudeMcpProbe::Error { detail }) => ClaudeMcpAction::Error {
            detail: detail.clone(),
        },
    }
}

/// Purely compute the before/after plan for a single client configuration file.
pub fn plan_file_change(
    client: ClientTarget,
    mode: SetupMode,
    logical_path: PathBuf,
    silt_bin: &str,
    snapshot: &FileSnapshot,
    last_install: Option<&LastInstallRecord>,
) -> PlannedFile {
    match snapshot {
        FileSnapshot::Unreadable(reason) => PlannedFile {
            client,
            effective_path: logical_path.clone(),
            logical_path,
            is_symlink: false,
            action: FilePlanAction::Unsupported {
                reason: reason.clone(),
            },
        },
        FileSnapshot::Absent => match mode {
            SetupMode::Uninstall => PlannedFile {
                client,
                effective_path: logical_path.clone(),
                logical_path,
                is_symlink: false,
                action: FilePlanAction::NoChange {
                    reason: "file absent",
                },
            },
            SetupMode::Install => {
                let action = compute_install_action(client, None, None, None, silt_bin);
                PlannedFile {
                    client,
                    effective_path: logical_path.clone(),
                    logical_path,
                    is_symlink: false,
                    action,
                }
            }
        },
        FileSnapshot::Present {
            bytes,
            sha256,
            mode: file_mode,
            effective_path,
            is_symlink,
        } => {
            let action = match mode {
                SetupMode::Install => match std::str::from_utf8(bytes) {
                    Ok(text) => compute_install_action(
                        client,
                        Some(text),
                        Some(sha256.as_str()),
                        *file_mode,
                        silt_bin,
                    ),
                    Err(_) => FilePlanAction::Unsupported {
                        reason: String::from("file is not valid UTF-8"),
                    },
                },
                SetupMode::Uninstall => compute_uninstall_action(
                    client,
                    bytes,
                    sha256,
                    *file_mode,
                    *is_symlink,
                    silt_bin,
                    last_install,
                ),
            };
            PlannedFile {
                client,
                logical_path,
                effective_path: effective_path.clone(),
                is_symlink: *is_symlink,
                action,
            }
        }
    }
}

fn compute_install_action(
    client: ClientTarget,
    existing_text: Option<&str>,
    before_sha256: Option<&str>,
    mode: Option<u32>,
    silt_bin: &str,
) -> FilePlanAction {
    let summary = install_summary(client, silt_bin);
    match client {
        ClientTarget::ClaudeCode => {
            let hook_cmd = format_hook_command(silt_bin, client.as_str());
            json_result_to_action(
                edit_claude_settings_install(existing_text, &hook_cmd),
                before_sha256,
                mode,
                summary,
            )
        }
        ClientTarget::Codex => {
            let hook_cmd = format_hook_command(silt_bin, client.as_str());
            codex_result_to_action(
                edit_codex_config_install(existing_text, silt_bin, &hook_cmd),
                before_sha256,
                mode,
                summary,
            )
        }
        ClientTarget::Antigravity => json_result_to_action(
            edit_antigravity_mcp_install(existing_text, silt_bin),
            before_sha256,
            mode,
            summary,
        ),
    }
}

fn compute_uninstall_action(
    client: ClientTarget,
    current_bytes: &[u8],
    current_sha256: &str,
    mode: Option<u32>,
    is_symlink: bool,
    silt_bin: &str,
    last_install: Option<&LastInstallRecord>,
) -> FilePlanAction {
    // If the file still matches the exact post-install hash recorded in the ledger,
    // restore the original backup verbatim (only if that backup itself contains no
    // Siltbed entries) or remove the file if setup created it.
    if let Some(rec) = last_install
        && rec.after_sha256 == current_sha256
    {
        if !rec.before_existed && !is_symlink {
            return FilePlanAction::RemoveCreatedFile {
                before_sha256: current_sha256.to_string(),
                mode,
                summary: String::from("remove file created by silt setup"),
            };
        }
        if rec.before_existed
            && let (Some(backup_bytes), Some(expected_before)) =
                (&rec.backup_bytes, &rec.before_sha256)
            && sha256_hex(backup_bytes) == *expected_before
            && backup_is_clean_of_siltbed(client, backup_bytes, silt_bin)
        {
            return FilePlanAction::RestoreBackup {
                before_sha256: current_sha256.to_string(),
                backup_bytes: backup_bytes.clone(),
                after_sha256: expected_before.clone(),
                mode,
                summary: String::from("restore pre-setup backup verbatim"),
            };
        }
    }

    // Otherwise remove only Siltbed's own entries while keeping user edits intact.
    let Ok(text) = std::str::from_utf8(current_bytes) else {
        return FilePlanAction::Unsupported {
            reason: String::from("file is not valid UTF-8"),
        };
    };
    let summary = uninstall_summary(client);
    match client {
        ClientTarget::ClaudeCode => {
            let hook_cmd = format_hook_command(silt_bin, client.as_str());
            json_result_to_action(
                edit_claude_settings_uninstall(text, &hook_cmd),
                Some(current_sha256),
                mode,
                summary,
            )
        }
        ClientTarget::Codex => {
            let hook_cmd = format_hook_command(silt_bin, client.as_str());
            codex_result_to_action(
                edit_codex_config_uninstall(text, silt_bin, &hook_cmd),
                Some(current_sha256),
                mode,
                summary,
            )
        }
        ClientTarget::Antigravity => json_result_to_action(
            edit_antigravity_mcp_uninstall(text, silt_bin),
            Some(current_sha256),
            mode,
            summary,
        ),
    }
}

fn backup_is_clean_of_siltbed(client: ClientTarget, backup_bytes: &[u8], silt_bin: &str) -> bool {
    let Ok(backup_text) = std::str::from_utf8(backup_bytes) else {
        return false;
    };
    match client {
        ClientTarget::ClaudeCode => {
            let hook_cmd = format_hook_command(silt_bin, client.as_str());
            matches!(
                edit_claude_settings_uninstall(backup_text, &hook_cmd),
                JsonEditResult::Unchanged
            )
        }
        ClientTarget::Codex => {
            let hook_cmd = format_hook_command(silt_bin, client.as_str());
            matches!(
                edit_codex_config_uninstall(backup_text, silt_bin, &hook_cmd),
                CodexEditResult::Unchanged
            )
        }
        ClientTarget::Antigravity => matches!(
            edit_antigravity_mcp_uninstall(backup_text, silt_bin),
            JsonEditResult::Unchanged
        ),
    }
}

fn json_result_to_action(
    res: JsonEditResult,
    before_sha256: Option<&str>,
    mode: Option<u32>,
    summary: String,
) -> FilePlanAction {
    match res {
        JsonEditResult::Unchanged => FilePlanAction::NoChange {
            reason: "already up to date",
        },
        JsonEditResult::Modified(new_text) => {
            let new_bytes = new_text.into_bytes();
            let after_sha256 = sha256_hex(&new_bytes);
            match before_sha256 {
                Some(before) => FilePlanAction::Modify {
                    before_sha256: before.to_string(),
                    new_bytes,
                    after_sha256,
                    mode,
                    summary,
                },
                None => FilePlanAction::Create {
                    new_bytes,
                    after_sha256,
                    summary,
                },
            }
        }
        JsonEditResult::Conflict(reason) => FilePlanAction::Conflict { reason },
        JsonEditResult::Unsupported(reason) => FilePlanAction::Unsupported { reason },
    }
}

fn codex_result_to_action(
    res: CodexEditResult,
    before_sha256: Option<&str>,
    mode: Option<u32>,
    summary: String,
) -> FilePlanAction {
    match res {
        CodexEditResult::Unchanged => FilePlanAction::NoChange {
            reason: "already up to date",
        },
        CodexEditResult::Modified(new_text) => {
            let new_bytes = new_text.into_bytes();
            let after_sha256 = sha256_hex(&new_bytes);
            match before_sha256 {
                Some(before) => FilePlanAction::Modify {
                    before_sha256: before.to_string(),
                    new_bytes,
                    after_sha256,
                    mode,
                    summary,
                },
                None => FilePlanAction::Create {
                    new_bytes,
                    after_sha256,
                    summary,
                },
            }
        }
        CodexEditResult::Conflict(reason) => FilePlanAction::Conflict { reason },
        CodexEditResult::Unsupported(reason) => FilePlanAction::Unsupported { reason },
    }
}

fn install_summary(client: ClientTarget, silt_bin: &str) -> String {
    match client {
        ClientTarget::ClaudeCode => format!(
            "append SessionStart hook: {}",
            format_hook_command(silt_bin, "claude_code")
        ),
        ClientTarget::Codex => format!(
            "add [mcp_servers.siltbed] ({silt_bin} mcp --client codex, env_vars=[\"T3CODE_THREAD_ID\"]) and [[hooks.SessionStart]] ({})",
            format_hook_command(silt_bin, "codex")
        ),
        ClientTarget::Antigravity => {
            format!("add mcpServers.siltbed ({silt_bin} mcp --client antigravity)")
        }
    }
}

fn uninstall_summary(client: ClientTarget) -> String {
    match client {
        ClientTarget::ClaudeCode => String::from("remove Siltbed SessionStart hook entry"),
        ClientTarget::Codex => {
            String::from("remove [mcp_servers.siltbed] and Siltbed [[hooks.SessionStart]] entry")
        }
        ClientTarget::Antigravity => String::from("remove mcpServers.siltbed entry"),
    }
}

/// Format a human-readable summary of a `SetupPlan` before confirmation or in `--dry-run`.
pub fn format_plan_report(plan: &SetupPlan) -> String {
    let mut out = String::new();
    let mode_label = match plan.mode {
        SetupMode::Install => "install",
        SetupMode::Uninstall => "uninstall",
    };
    let _ = writeln!(out, "silt setup plan ({mode_label}):");

    write_access_policy_plan(&mut out, plan.mode, &plan.access_policy);
    write_program_plan(&mut out, plan.mode, &plan.program, plan.debug_build_warning);
    write_symlink_plan(&mut out, &plan.symlink);
    write_path_silt_hint(&mut out, plan.mode, &plan.path_silt);
    for (client, dir) in &plan.skipped_clients {
        let _ = writeln!(
            out,
            "  [{}] skip ({} does not exist)",
            client.as_str(),
            dir.display()
        );
    }
    for file in &plan.files {
        write_file_plan(&mut out, file);
    }
    if let Some(mcp) = &plan.claude_mcp {
        write_claude_mcp_plan(&mut out, mcp);
    }
    write_autostart_plan(&mut out, &plan.autostart);

    out
}

fn write_access_policy_plan(out: &mut String, mode: SetupMode, action: &AccessPolicyPlanAction) {
    if mode != SetupMode::Install {
        return;
    }
    match action {
        AccessPolicyPlanAction::NoChange { current } => {
            let _ = writeln!(
                out,
                "  [access] agent_mode={} (unchanged)",
                current.cli_str()
            );
        }
        AccessPolicyPlanAction::Set {
            from,
            to,
            is_relaxing,
        } => {
            let from_label = from.map_or("new store (default full)", AgentAccessMode::cli_str);
            let _ = writeln!(
                out,
                "  [access] set agent_mode: {from_label} -> {} (applied before client configs)",
                to.cli_str()
            );
            if *is_relaxing {
                let consequence = match to {
                    AgentAccessMode::WriteOnly => {
                        "agents will be allowed to submit memory proposals via `remember`"
                    }
                    AgentAccessMode::Full => {
                        "agents will be allowed to read active memories, search transcripts, receive session-start injections, and remember/archive"
                    }
                    AgentAccessMode::HumanOnly => "",
                };
                if !consequence.is_empty() {
                    let _ = writeln!(out, "  [access] WARNING (relaxing): {consequence}");
                }
            }
        }
    }
}

fn write_program_plan(
    out: &mut String,
    mode: SetupMode,
    program: &ProgramAction,
    debug_build_warning: bool,
) {
    if mode == SetupMode::Install && debug_build_warning {
        let _ = writeln!(
            out,
            "  [program] WARNING: installing from a debug build; for daily use, run `cargo build --release && target/release/silt setup`"
        );
    }
    match program {
        ProgramAction::NoChange {
            target_path,
            reason,
        } => {
            if mode == SetupMode::Install {
                let _ = writeln!(
                    out,
                    "  [program] unchanged {} ({reason})",
                    target_path.display()
                );
            }
        }
        ProgramAction::Install { target_path, .. } => {
            let _ = writeln!(
                out,
                "  [program] install {} (0700, verify with `--version`)",
                target_path.display()
            );
        }
        ProgramAction::Conflict { path, reason } => {
            let _ = writeln!(out, "  [program] CONFLICT {}: {reason}", path.display());
        }
    }
}

fn write_path_silt_hint(out: &mut String, mode: SetupMode, status: &PathSiltStatus) {
    if mode != SetupMode::Install {
        return;
    }
    if let PathSiltStatus::Differs { found, installed } = status {
        let _ = writeln!(
            out,
            "  [path] note: `silt` on PATH resolves to {}, not {}; to replace it with a symlink, run: ln -sf {} {}",
            found.display(),
            installed.display(),
            shell_quote(&installed.to_string_lossy()),
            shell_quote(&found.to_string_lossy()),
        );
    }
}

fn write_autostart_plan(out: &mut String, autostart: &AutostartAction) {
    match autostart {
        AutostartAction::NoChange { reason } => {
            let _ = writeln!(out, "  [autostart] unchanged ({reason})");
        }
        AutostartAction::Enable {
            plist_path,
            currently_loaded,
            ..
        } => {
            let reload = if *currently_loaded {
                "bootout existing, "
            } else {
                ""
            };
            let _ = writeln!(
                out,
                "  [autostart] enable {} (create 0644, {reload}stop running daemon if any, launchctl bootstrap)",
                plist_path.display()
            );
        }
        AutostartAction::Update {
            plist_path,
            currently_loaded,
            ..
        } => {
            let reload = if *currently_loaded {
                "bootout existing, "
            } else {
                ""
            };
            let _ = writeln!(
                out,
                "  [autostart] update {} (backup, write 0644, {reload}stop running daemon if any, launchctl bootstrap)",
                plist_path.display()
            );
        }
        AutostartAction::LoadOnly { plist_path } => {
            let _ = writeln!(
                out,
                "  [autostart] load {} (plist up to date; stop running daemon if any, launchctl bootstrap)",
                plist_path.display()
            );
        }
        AutostartAction::Disable {
            plist_path,
            currently_loaded,
            ..
        } => {
            let bootout = if *currently_loaded {
                "launchctl bootout, "
            } else {
                ""
            };
            let _ = writeln!(
                out,
                "  [autostart] disable {} ({bootout}remove unmodified plist)",
                plist_path.display()
            );
        }
        AutostartAction::DisableUnloadOnly { plist_path } => {
            let _ = writeln!(
                out,
                "  [autostart] disable {} (launchctl bootout; plist already absent)",
                plist_path.display()
            );
        }
        AutostartAction::DisableKeepModified {
            plist_path,
            currently_loaded,
            reason,
        } => {
            let bootout = if *currently_loaded {
                "launchctl bootout, "
            } else {
                ""
            };
            let _ = writeln!(
                out,
                "  [autostart] CONFLICT {}: {bootout}{reason}",
                plist_path.display()
            );
        }
        AutostartAction::Conflict { plist_path, reason } => {
            let _ = writeln!(
                out,
                "  [autostart] CONFLICT {}: {reason} (left untouched)",
                plist_path.display()
            );
        }
        AutostartAction::Skipped { reason } => {
            let _ = writeln!(out, "  [autostart] skip: {reason}");
        }
        AutostartAction::Unsupported { reason } => {
            let _ = writeln!(out, "  [autostart] UNSUPPORTED: {reason}");
        }
        AutostartAction::Error { detail } => {
            let _ = writeln!(out, "  [autostart] ERROR: {detail}");
        }
    }
}

fn write_symlink_plan(out: &mut String, symlink: &SymlinkAction) {
    match symlink {
        SymlinkAction::NoChange => {}
        SymlinkAction::Create {
            link_path,
            target_exe,
        } => {
            let _ = writeln!(
                out,
                "  [symlink] create {} -> {}",
                link_path.display(),
                target_exe.display()
            );
        }
        SymlinkAction::Update {
            link_path,
            old_target,
            target_exe,
        } => {
            let _ = writeln!(
                out,
                "  [symlink] update {} ({} -> {})",
                link_path.display(),
                old_target.display(),
                target_exe.display()
            );
        }
        SymlinkAction::Conflict { link_path, reason } => {
            let _ = writeln!(
                out,
                "  [symlink] CONFLICT {}: {reason}",
                link_path.display()
            );
        }
    }
}

fn write_file_plan(out: &mut String, file: &PlannedFile) {
    let target_note = if file.is_symlink {
        format!(
            "{} -> {}",
            file.logical_path.display(),
            file.effective_path.display()
        )
    } else {
        file.logical_path.display().to_string()
    };
    match &file.action {
        FilePlanAction::NoChange { reason } => {
            let _ = writeln!(
                out,
                "  [{}] unchanged {target_note} ({reason})",
                file.client.as_str()
            );
        }
        FilePlanAction::Create { summary, .. } => {
            let _ = writeln!(
                out,
                "  [{}] create {target_note}: {summary}",
                file.client.as_str()
            );
        }
        FilePlanAction::Modify { summary, .. } => {
            let _ = writeln!(
                out,
                "  [{}] modify {target_note}: {summary}",
                file.client.as_str()
            );
        }
        FilePlanAction::RestoreBackup { summary, .. } => {
            let _ = writeln!(
                out,
                "  [{}] restore {target_note}: {summary}",
                file.client.as_str()
            );
        }
        FilePlanAction::RemoveCreatedFile { summary, .. } => {
            let _ = writeln!(
                out,
                "  [{}] remove {target_note}: {summary}",
                file.client.as_str()
            );
        }
        FilePlanAction::Skipped { reason } => {
            let _ = writeln!(
                out,
                "  [{}] skip {target_note}: {reason}",
                file.client.as_str()
            );
        }
        FilePlanAction::Conflict { reason } => {
            let _ = writeln!(
                out,
                "  [{}] CONFLICT {target_note}: {reason} (left untouched)",
                file.client.as_str()
            );
        }
        FilePlanAction::Unsupported { reason } => {
            let _ = writeln!(
                out,
                "  [{}] UNSUPPORTED {target_note}: {reason} (left untouched)",
                file.client.as_str()
            );
        }
    }
}

fn write_claude_mcp_plan(out: &mut String, mcp: &ClaudeMcpAction) {
    match mcp {
        ClaudeMcpAction::NoChange { reason } => {
            let _ = writeln!(out, "  [claude_code mcp] unchanged ({reason})");
        }
        ClaudeMcpAction::Add { silt_bin } => {
            let _ = writeln!(
                out,
                "  [claude_code mcp] run: {}",
                format_manual_claude_mcp_add(silt_bin)
            );
        }
        ClaudeMcpAction::Remove { .. } => {
            let _ = writeln!(
                out,
                "  [claude_code mcp] run: {}",
                format_manual_claude_mcp_remove()
            );
        }
        ClaudeMcpAction::Skipped { reason } => {
            let _ = writeln!(out, "  [claude_code mcp] skip: {reason}");
        }
        ClaudeMcpAction::ManualRequired { command } => {
            let _ = writeln!(
                out,
                "  [claude_code mcp] `claude` not found on PATH; run manually: {command}"
            );
        }
        ClaudeMcpAction::Conflict {
            detail,
            manual_command: Some(cmd),
        } => {
            let _ = writeln!(
                out,
                "  [claude_code mcp] CONFLICT: {detail} (left untouched; remove manually if desired: {cmd})"
            );
        }
        ClaudeMcpAction::Conflict {
            detail,
            manual_command: None,
        } => {
            let _ = writeln!(
                out,
                "  [claude_code mcp] CONFLICT: {detail} (left untouched)"
            );
        }
        ClaudeMcpAction::Error { detail } => {
            let _ = writeln!(out, "  [claude_code mcp] ERROR: {detail} (left untouched)");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uninstall_prefers_verbatim_backup_when_unmodified_and_edits_when_modified() {
        let orig = b"{\n  \"theme\": \"dark\"\n}\n";
        let orig_sha = sha256_hex(orig);
        let silt_bin = "/tmp/u/.siltbed/bin/silt";
        let path = PathBuf::from("/tmp/u/.gemini/config/mcp_config.json");

        let install_plan = plan_file_change(
            ClientTarget::Antigravity,
            SetupMode::Install,
            path.clone(),
            silt_bin,
            &FileSnapshot::Present {
                bytes: orig.to_vec(),
                sha256: orig_sha.clone(),
                mode: Some(0o644),
                effective_path: path.clone(),
                is_symlink: false,
            },
            None,
        );
        let FilePlanAction::Modify {
            new_bytes,
            after_sha256,
            ..
        } = install_plan.action
        else {
            panic!("expected Modify");
        };

        let last_record = LastInstallRecord {
            before_existed: true,
            before_sha256: Some(orig_sha.clone()),
            after_sha256: after_sha256.clone(),
            backup_bytes: Some(orig.to_vec()),
        };

        // Unmodified after install -> verbatim backup restore.
        let restore_plan = plan_file_change(
            ClientTarget::Antigravity,
            SetupMode::Uninstall,
            path.clone(),
            silt_bin,
            &FileSnapshot::Present {
                bytes: new_bytes.clone(),
                sha256: after_sha256.clone(),
                mode: Some(0o644),
                effective_path: path.clone(),
                is_symlink: false,
            },
            Some(&last_record),
        );
        assert!(matches!(
            restore_plan.action,
            FilePlanAction::RestoreBackup {
                ref backup_bytes,
                ..
            } if backup_bytes == orig
        ));

        // User modified file after install -> edit only Siltbed entry, keep user's edit.
        let user_modified = String::from_utf8(new_bytes)
            .unwrap()
            .replace("\"dark\"", "\"light\"");
        let user_bytes = user_modified.into_bytes();
        let user_sha = sha256_hex(&user_bytes);
        let edit_plan = plan_file_change(
            ClientTarget::Antigravity,
            SetupMode::Uninstall,
            path.clone(),
            silt_bin,
            &FileSnapshot::Present {
                bytes: user_bytes,
                sha256: user_sha,
                mode: Some(0o644),
                effective_path: path,
                is_symlink: false,
            },
            Some(&last_record),
        );
        let FilePlanAction::Modify {
            new_bytes: after_uninstall,
            ..
        } = edit_plan.action
        else {
            panic!("expected Modify");
        };
        let text = String::from_utf8(after_uninstall).unwrap();
        assert!(text.contains("\"light\""));
        assert!(!text.contains("siltbed"));
    }

    #[test]
    fn uninstall_skips_restore_when_backup_contains_siltbed_entry() {
        let silt_bin = "/tmp/u/.siltbed/bin/silt";
        let path = PathBuf::from("/tmp/u/.codex/config.toml");

        let intermediate_backup = format!(
            "# top\nmodel = \"o3\"\n\n[mcp_servers.siltbed]\ncommand = \"{silt_bin}\"\nargs = [\"mcp\", \"--client\", \"codex\"]\nenv_vars = [\"T3CODE_THREAD_ID\"]\n"
        );
        let backup_bytes = intermediate_backup.as_bytes().to_vec();
        let backup_sha = sha256_hex(&backup_bytes);

        let install_plan = plan_file_change(
            ClientTarget::Codex,
            SetupMode::Install,
            path.clone(),
            silt_bin,
            &FileSnapshot::Present {
                bytes: backup_bytes.clone(),
                sha256: backup_sha.clone(),
                mode: Some(0o600),
                effective_path: path.clone(),
                is_symlink: false,
            },
            None,
        );
        let FilePlanAction::Modify {
            new_bytes,
            after_sha256,
            ..
        } = install_plan.action
        else {
            panic!("expected Modify");
        };

        let last_record = LastInstallRecord {
            before_existed: true,
            before_sha256: Some(backup_sha),
            after_sha256: after_sha256.clone(),
            backup_bytes: Some(backup_bytes),
        };

        let uninstall_plan = plan_file_change(
            ClientTarget::Codex,
            SetupMode::Uninstall,
            path.clone(),
            silt_bin,
            &FileSnapshot::Present {
                bytes: new_bytes,
                sha256: after_sha256,
                mode: Some(0o600),
                effective_path: path,
                is_symlink: false,
            },
            Some(&last_record),
        );
        let FilePlanAction::Modify {
            new_bytes: cleaned, ..
        } = uninstall_plan.action
        else {
            panic!(
                "expected Modify instead of RestoreBackup, got {:?}",
                uninstall_plan.action
            );
        };
        let cleaned_str = String::from_utf8(cleaned).unwrap();
        assert!(cleaned_str.contains("model = \"o3\""));
        assert!(!cleaned_str.contains("siltbed"));
        assert!(!cleaned_str.contains("SessionStart"));
    }
}
