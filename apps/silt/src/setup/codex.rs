//! Comment- and order-preserving TOML editor for Codex `~/.codex/config.toml`.

use std::str::FromStr;

use toml_edit::{Array, ArrayOfTables, DocumentMut, InlineTable, Item, Table, Value};

use super::shell::is_siltbed_hook_command;

const CODEX_HOOK_TIMEOUT: i64 = 5;
const CODEX_MCP_ARGS: [&str; 3] = ["mcp", "--client", "codex"];
const CODEX_MCP_ENV_VARS: [&str; 1] = ["T3CODE_THREAD_ID"];

/// Outcome of a pure Codex TOML edit operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodexEditResult {
    /// File already matches the desired state; no write required.
    Unchanged,
    /// File content updated cleanly while preserving existing comments and order.
    Modified(String),
    /// Existing Siltbed entry differs from what setup expects; left untouched.
    Conflict(String),
    /// File is invalid TOML or has unexpected types; left untouched.
    Unsupported(String),
}

/// Read-only inspection result of `~/.codex/config.toml` for `silt doctor`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CodexInspection {
    pub mcp_command: Option<String>,
    pub mcp_args: Vec<String>,
    pub hook_command: Option<String>,
}

/// Plan installing Siltbed MCP and `SessionStart` hook into `~/.codex/config.toml`.
pub fn edit_codex_config_install(
    existing: Option<&str>,
    silt_bin: &str,
    hook_cmd: &str,
) -> CodexEditResult {
    let mut doc = match existing {
        Some(src) => match DocumentMut::from_str(src) {
            Ok(doc) => doc,
            Err(err) => return CodexEditResult::Unsupported(invalid_toml(&err)),
        },
        None => DocumentMut::new(),
    };

    let mcp_state = match inspect_mcp_table(&doc, silt_bin) {
        Ok(state) => state,
        Err(res) => return res,
    };
    let hook_state = match inspect_hook_table(&doc, hook_cmd) {
        Ok(state) => state,
        Err(res) => return res,
    };

    if mcp_state == SectionState::Exact && hook_state == SectionState::Exact {
        return CodexEditResult::Unchanged;
    }

    if mcp_state == SectionState::Absent {
        insert_codex_mcp(&mut doc, silt_bin);
    }
    if hook_state == SectionState::Absent
        && let Err(res) = insert_codex_hook(&mut doc, hook_cmd)
    {
        return res;
    }

    let rendered = normalize_trailing_newline(doc.to_string());
    if DocumentMut::from_str(&rendered).is_err() {
        return CodexEditResult::Unsupported(String::from("internal TOML validation failed"));
    }
    CodexEditResult::Modified(rendered)
}

/// Plan removing Siltbed MCP and `SessionStart` hook from `~/.codex/config.toml`
/// when the file was modified after install and cannot be restored verbatim.
pub fn edit_codex_config_uninstall(src: &str, silt_bin: &str, hook_cmd: &str) -> CodexEditResult {
    let mut doc = match DocumentMut::from_str(src) {
        Ok(doc) => doc,
        Err(err) => return CodexEditResult::Unsupported(invalid_toml(&err)),
    };

    let mcp_state = match inspect_mcp_table(&doc, silt_bin) {
        Ok(state) => state,
        Err(res) => return res,
    };
    let hook_state = match inspect_hook_table(&doc, hook_cmd) {
        Ok(state) => state,
        Err(res) => return res,
    };

    if mcp_state == SectionState::Absent && hook_state == SectionState::Absent {
        return CodexEditResult::Unchanged;
    }

    if mcp_state == SectionState::Exact {
        remove_codex_mcp(&mut doc);
    }
    if hook_state == SectionState::Exact {
        remove_codex_hook(&mut doc, hook_cmd);
    }

    let rendered = doc.to_string();
    let rendered = if rendered.trim().is_empty() {
        String::new()
    } else {
        normalize_trailing_newline(rendered)
    };
    if DocumentMut::from_str(&rendered).is_err() {
        return CodexEditResult::Unsupported(String::from("internal TOML validation failed"));
    }
    CodexEditResult::Modified(rendered)
}

/// Read-only inspection of `~/.codex/config.toml` for `silt doctor`.
pub fn inspect_codex_config(src: &str) -> Result<CodexInspection, String> {
    let doc = DocumentMut::from_str(src).map_err(|err| invalid_toml(&err))?;
    let mut out = CodexInspection::default();

    if let Some(mcp_servers) = doc.get("mcp_servers") {
        let servers_tbl = mcp_servers
            .as_table_like()
            .ok_or_else(|| String::from("`mcp_servers` must be a TOML table"))?;
        if let Some(siltbed_item) = servers_tbl.get("siltbed") {
            let tbl = siltbed_item
                .as_table_like()
                .ok_or_else(|| String::from("`mcp_servers.siltbed` must be a TOML table"))?;
            let cmd = tbl
                .get("command")
                .and_then(Item::as_str)
                .ok_or_else(|| String::from("`mcp_servers.siltbed.command` must be a string"))?;
            out.mcp_command = Some(cmd.to_string());
            if let Some(args_item) = tbl.get("args") {
                let arr = args_item
                    .as_array()
                    .ok_or_else(|| String::from("`mcp_servers.siltbed.args` must be an array"))?;
                for v in arr {
                    let s = v.as_str().ok_or_else(|| {
                        String::from("`mcp_servers.siltbed.args` elements must be strings")
                    })?;
                    out.mcp_args.push(s.to_string());
                }
            }
        }
    }

    if let Some(hooks_item) = doc.get("hooks") {
        let hooks_tbl = hooks_item
            .as_table_like()
            .ok_or_else(|| String::from("`hooks` must be a TOML table"))?;
        if let Some(ss_item) = hooks_tbl.get("SessionStart") {
            match ss_item {
                Item::ArrayOfTables(aot) => {
                    for tbl in aot {
                        if let Some(cmd) = extract_siltbed_codex_hook_from_table(tbl) {
                            out.hook_command = Some(cmd.to_string());
                            break;
                        }
                    }
                }
                Item::Value(Value::Array(arr)) => {
                    for val in arr {
                        if let Some(tbl) = val.as_inline_table()
                            && let Some(cmd) = extract_siltbed_codex_hook_from_inline(tbl)
                        {
                            out.hook_command = Some(cmd.to_string());
                            break;
                        }
                    }
                }
                _ => {
                    return Err(String::from(
                        "`hooks.SessionStart` must be an array of tables or array",
                    ));
                }
            }
        }
    }

    Ok(out)
}

/// Without the offending line, which the full message quotes and which may hold a secret.
fn invalid_toml(err: &toml_edit::TomlError) -> String {
    format!("invalid TOML: {}", err.message())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SectionState {
    Absent,
    Exact,
}

fn inspect_mcp_table(doc: &DocumentMut, silt_bin: &str) -> Result<SectionState, CodexEditResult> {
    let Some(mcp_servers) = doc.get("mcp_servers") else {
        return Ok(SectionState::Absent);
    };
    let Some(servers_tbl) = mcp_servers.as_table() else {
        return Err(CodexEditResult::Unsupported(String::from(
            "`mcp_servers` must be a standard TOML table",
        )));
    };
    let Some(siltbed_item) = servers_tbl.get("siltbed") else {
        return Ok(SectionState::Absent);
    };
    let Some(tbl) = siltbed_item.as_table_like() else {
        return Err(CodexEditResult::Conflict(String::from(
            "`mcp_servers.siltbed` already exists with an unexpected type",
        )));
    };
    if is_exact_codex_mcp(tbl, silt_bin) {
        Ok(SectionState::Exact)
    } else {
        Err(CodexEditResult::Conflict(String::from(
            "`mcp_servers.siltbed` already exists with different settings",
        )))
    }
}

fn is_exact_codex_mcp(tbl: &dyn toml_edit::TableLike, silt_bin: &str) -> bool {
    if tbl.len() != 3 {
        return false;
    }
    let cmd_ok = tbl.get("command").and_then(Item::as_str) == Some(silt_bin);
    let args_ok = tbl
        .get("args")
        .and_then(Item::as_array)
        .is_some_and(|arr| array_eq_strs(arr, &CODEX_MCP_ARGS));
    let env_ok = tbl
        .get("env_vars")
        .and_then(Item::as_array)
        .is_some_and(|arr| array_eq_strs(arr, &CODEX_MCP_ENV_VARS));
    cmd_ok && args_ok && env_ok
}

fn inspect_hook_table(doc: &DocumentMut, hook_cmd: &str) -> Result<SectionState, CodexEditResult> {
    let Some(hooks_item) = doc.get("hooks") else {
        return Ok(SectionState::Absent);
    };
    let Some(hooks_tbl) = hooks_item.as_table() else {
        return Err(CodexEditResult::Unsupported(String::from(
            "`hooks` must be a standard TOML table",
        )));
    };
    let Some(ss_item) = hooks_tbl.get("SessionStart") else {
        return Ok(SectionState::Absent);
    };

    match ss_item {
        Item::ArrayOfTables(aot) => {
            let mut found_exact = false;
            for tbl in aot {
                if is_exact_codex_hook_table(tbl, hook_cmd) {
                    found_exact = true;
                } else if extract_siltbed_codex_hook_from_table(tbl).is_some() {
                    return Err(CodexEditResult::Conflict(String::from(
                        "`hooks.SessionStart` already contains a different Siltbed hook entry",
                    )));
                }
            }
            Ok(if found_exact {
                SectionState::Exact
            } else {
                SectionState::Absent
            })
        }
        Item::Value(Value::Array(arr)) => {
            let mut found_exact = false;
            for val in arr {
                let Some(tbl) = val.as_inline_table() else {
                    continue;
                };
                if is_exact_codex_hook_inline(tbl, hook_cmd) {
                    found_exact = true;
                } else if extract_siltbed_codex_hook_from_inline(tbl).is_some() {
                    return Err(CodexEditResult::Conflict(String::from(
                        "`hooks.SessionStart` already contains a different Siltbed hook entry",
                    )));
                }
            }
            Ok(if found_exact {
                SectionState::Exact
            } else {
                SectionState::Absent
            })
        }
        _ => Err(CodexEditResult::Unsupported(String::from(
            "`hooks.SessionStart` must be an array of tables or array",
        ))),
    }
}

fn is_exact_codex_hook_table(tbl: &Table, hook_cmd: &str) -> bool {
    if tbl.len() != 1 {
        return false;
    }
    let Some(arr) = tbl.get("hooks").and_then(Item::as_array) else {
        return false;
    };
    is_exact_codex_inner_hooks(arr, hook_cmd)
}

fn is_exact_codex_hook_inline(tbl: &InlineTable, hook_cmd: &str) -> bool {
    if tbl.len() != 1 {
        return false;
    }
    let Some(Value::Array(arr)) = tbl.get("hooks") else {
        return false;
    };
    is_exact_codex_inner_hooks(arr, hook_cmd)
}

fn is_exact_codex_inner_hooks(arr: &Array, hook_cmd: &str) -> bool {
    if arr.len() != 1 {
        return false;
    }
    let Some(inner) = arr.get(0).and_then(Value::as_inline_table) else {
        return false;
    };
    if inner.len() != 3 {
        return false;
    }
    let type_ok = inner.get("type").and_then(Value::as_str) == Some("command");
    let cmd_ok = inner.get("command").and_then(Value::as_str) == Some(hook_cmd);
    let timeout_ok = inner.get("timeout").and_then(Value::as_integer) == Some(CODEX_HOOK_TIMEOUT);
    type_ok && cmd_ok && timeout_ok
}

fn extract_siltbed_codex_hook_from_table(tbl: &Table) -> Option<&str> {
    let arr = tbl.get("hooks").and_then(Item::as_array)?;
    extract_siltbed_codex_hook_from_array(arr)
}

fn extract_siltbed_codex_hook_from_inline(tbl: &InlineTable) -> Option<&str> {
    let Value::Array(arr) = tbl.get("hooks")? else {
        return None;
    };
    extract_siltbed_codex_hook_from_array(arr)
}

fn extract_siltbed_codex_hook_from_array(arr: &Array) -> Option<&str> {
    for val in arr {
        let Some(inner) = val.as_inline_table() else {
            continue;
        };
        if inner.get("type").and_then(Value::as_str) != Some("command") {
            continue;
        }
        if let Some(cmd) = inner.get("command").and_then(Value::as_str)
            && is_siltbed_hook_command(cmd, "codex")
        {
            return Some(cmd);
        }
    }
    None
}

fn insert_codex_mcp(doc: &mut DocumentMut, silt_bin: &str) {
    if doc.get("mcp_servers").is_none() {
        let mut servers = Table::new();
        servers.set_implicit(true);
        doc.insert("mcp_servers", Item::Table(servers));
    }

    let mut siltbed = Table::new();
    siltbed.insert("command", toml_edit::value(silt_bin));
    let mut args = Array::new();
    for a in CODEX_MCP_ARGS {
        args.push(a);
    }
    siltbed.insert("args", toml_edit::value(args));
    let mut env_vars = Array::new();
    for v in CODEX_MCP_ENV_VARS {
        env_vars.push(v);
    }
    siltbed.insert("env_vars", toml_edit::value(env_vars));

    if let Some(servers) = doc.get_mut("mcp_servers").and_then(Item::as_table_mut) {
        servers.insert("siltbed", Item::Table(siltbed));
    }
}

fn build_codex_hook_inline(hook_cmd: &str) -> InlineTable {
    let mut inner = InlineTable::new();
    inner.insert("type", Value::from("command"));
    inner.insert("command", Value::from(hook_cmd));
    inner.insert("timeout", Value::from(CODEX_HOOK_TIMEOUT));
    inner.fmt();
    inner
}

fn insert_codex_hook(doc: &mut DocumentMut, hook_cmd: &str) -> Result<(), CodexEditResult> {
    if doc.get("hooks").is_none() {
        let mut hooks = Table::new();
        hooks.set_implicit(true);
        doc.insert("hooks", Item::Table(hooks));
    }

    let Some(hooks_tbl) = doc.get_mut("hooks").and_then(Item::as_table_mut) else {
        return Err(CodexEditResult::Unsupported(String::from(
            "`hooks` must be a standard TOML table",
        )));
    };

    let mut inner_arr = Array::new();
    inner_arr.push(Value::InlineTable(build_codex_hook_inline(hook_cmd)));

    match hooks_tbl.get_mut("SessionStart") {
        None => {
            let mut aot = ArrayOfTables::new();
            let mut entry = Table::new();
            entry.insert("hooks", toml_edit::value(inner_arr));
            aot.push(entry);
            hooks_tbl.insert("SessionStart", Item::ArrayOfTables(aot));
        }
        Some(Item::ArrayOfTables(aot)) => {
            let mut entry = Table::new();
            entry.insert("hooks", toml_edit::value(inner_arr));
            aot.push(entry);
        }
        Some(Item::Value(Value::Array(arr))) => {
            let mut outer = InlineTable::new();
            outer.insert("hooks", Value::Array(inner_arr));
            outer.fmt();
            arr.push(Value::InlineTable(outer));
        }
        Some(_) => {
            return Err(CodexEditResult::Unsupported(String::from(
                "`hooks.SessionStart` must be an array of tables or array",
            )));
        }
    }
    Ok(())
}

fn remove_codex_mcp(doc: &mut DocumentMut) {
    let remove_parent =
        if let Some(servers) = doc.get_mut("mcp_servers").and_then(Item::as_table_mut) {
            servers.remove("siltbed");
            servers.is_empty()
        } else {
            false
        };
    if remove_parent {
        doc.remove("mcp_servers");
    }
}

fn remove_codex_hook(doc: &mut DocumentMut, hook_cmd: &str) {
    let remove_hooks_table =
        if let Some(hooks_tbl) = doc.get_mut("hooks").and_then(Item::as_table_mut) {
            let remove_ss = match hooks_tbl.get_mut("SessionStart") {
                Some(Item::ArrayOfTables(aot)) => {
                    aot.retain(|tbl| !is_exact_codex_hook_table(tbl, hook_cmd));
                    aot.is_empty()
                }
                Some(Item::Value(Value::Array(arr))) => {
                    arr.retain(|val| {
                        val.as_inline_table()
                            .is_none_or(|tbl| !is_exact_codex_hook_inline(tbl, hook_cmd))
                    });
                    arr.is_empty()
                }
                _ => false,
            };
            if remove_ss {
                hooks_tbl.remove("SessionStart");
            }
            hooks_tbl.is_empty()
        } else {
            false
        };
    if remove_hooks_table {
        doc.remove("hooks");
    }
}

fn array_eq_strs(arr: &Array, expected: &[&str]) -> bool {
    arr.len() == expected.len()
        && arr
            .iter()
            .zip(expected.iter())
            .all(|(val, exp)| val.as_str() == Some(*exp))
}

fn normalize_trailing_newline(mut s: String) -> String {
    if !s.is_empty() && !s.ends_with('\n') {
        s.push('\n');
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_install_preserves_comments_order_and_is_idempotent() {
        let existing = r#"# User's Codex config
model = "gpt-5"

# Existing MCP server
[mcp_servers.other]
command = "/usr/local/bin/other"
args = ["--flag"]

[[hooks.SessionStart]]
hooks = [{ type = "command", command = "echo hello", timeout = 3 }]
"#;
        let bin = "/Users/u/.siltbed/bin/silt";
        let hook_cmd = "/Users/u/.siltbed/bin/silt hook session-start --client codex";

        let CodexEditResult::Modified(updated) =
            edit_codex_config_install(Some(existing), bin, hook_cmd)
        else {
            panic!("expected Modified");
        };

        assert!(updated.contains("# User's Codex config"));
        assert!(updated.contains("# Existing MCP server"));
        assert!(updated.contains("[mcp_servers.other]"));
        assert!(updated.contains("[mcp_servers.siltbed]"));
        assert!(updated.contains("env_vars = [\"T3CODE_THREAD_ID\"]"));
        assert!(updated.contains("echo hello"));
        assert!(updated.contains(hook_cmd));

        // Repeat install is a no-op.
        assert_eq!(
            edit_codex_config_install(Some(&updated), bin, hook_cmd),
            CodexEditResult::Unchanged
        );

        // Conflict when different command exists.
        assert!(matches!(
            edit_codex_config_install(Some(&updated), "/other/silt", hook_cmd),
            CodexEditResult::Conflict(_)
        ));

        // Uninstall removes only Siltbed's sections and keeps comments and siblings.
        let CodexEditResult::Modified(uninstalled) =
            edit_codex_config_uninstall(&updated, bin, hook_cmd)
        else {
            panic!("expected Modified on uninstall");
        };
        assert!(uninstalled.contains("# User's Codex config"));
        assert!(uninstalled.contains("# Existing MCP server"));
        assert!(uninstalled.contains("[mcp_servers.other]"));
        assert!(uninstalled.contains("echo hello"));
        assert!(!uninstalled.contains("siltbed"));
        assert!(!uninstalled.contains(hook_cmd));
    }

    #[test]
    fn codex_rejects_broken_toml_and_wrong_types() {
        let bin = "/tmp/silt";
        let hook_cmd = "/tmp/silt hook session-start --client codex";

        assert!(matches!(
            edit_codex_config_install(Some("not = [valid toml"), bin, hook_cmd),
            CodexEditResult::Unsupported(_)
        ));
        assert!(matches!(
            edit_codex_config_install(Some("mcp_servers = \"wrong\"\n"), bin, hook_cmd),
            CodexEditResult::Unsupported(_)
        ));
    }
}
