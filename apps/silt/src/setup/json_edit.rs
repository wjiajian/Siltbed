//! Strict, order- and verbatim-preserving JSON editor for `silt setup`.
//!
//! Deliberately avoids `serde_json`'s `preserve_order` feature (which would
//! change map ordering workspace-wide and affect canonical content hashes).
//! Instead, a strict RFC 8259 parser records byte spans for every node and
//! rejects comments, trailing commas, duplicate keys, invalid escapes, and
//! non-standard syntax. Edits splice only the touched container so untouched
//! sibling entries retain their exact bytes and order.

use std::collections::HashSet;

use super::shell::is_siltbed_hook_command;

const MAX_JSON_DEPTH: usize = 128;
const CLAUDE_HOOK_TIMEOUT: i64 = 5;

/// Outcome of a pure JSON config edit operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JsonEditResult {
    /// File already matches the desired state; no write required.
    Unchanged,
    /// File content updated cleanly while preserving untouched regions verbatim.
    Modified(String),
    /// Existing Siltbed-named entry differs from what setup expects; left untouched.
    Conflict(String),
    /// File is not strict UTF-8 JSON or has unexpected schema types; left untouched.
    Unsupported(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Span {
    start: usize,
    end: usize,
}

#[derive(Debug, Clone)]
struct JsonMember {
    key: String,
    value: JsonNode,
    span: Span,
}

#[derive(Debug, Clone)]
enum JsonKind {
    Null,
    Bool,
    Number(String),
    String(String),
    Array(Vec<JsonNode>),
    Object(Vec<JsonMember>),
}

#[derive(Debug, Clone)]
struct JsonNode {
    span: Span,
    kind: JsonKind,
}

impl JsonNode {
    fn as_object(&self) -> Option<&[JsonMember]> {
        match &self.kind {
            JsonKind::Object(members) => Some(members),
            _ => None,
        }
    }

    fn as_array(&self) -> Option<&[JsonNode]> {
        match &self.kind {
            JsonKind::Array(items) => Some(items),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match &self.kind {
            JsonKind::String(s) => Some(s),
            _ => None,
        }
    }

    fn as_i64(&self) -> Option<i64> {
        match &self.kind {
            JsonKind::Number(raw) => raw.parse::<i64>().ok(),
            _ => None,
        }
    }
}

fn find_member<'a>(members: &'a [JsonMember], key: &str) -> Option<(usize, &'a JsonMember)> {
    members.iter().enumerate().find(|(_, m)| m.key == key)
}

/// Plan installing Siltbed's `SessionStart` hook into `~/.claude/settings.json`.
pub fn edit_claude_settings_install(existing: Option<&str>, hook_cmd: &str) -> JsonEditResult {
    let Some(src) = existing else {
        let content = render_fresh_claude_settings(hook_cmd);
        return validate_or_unsupported(content);
    };

    let root = match parse_strict_json(src) {
        Ok(node) => node,
        Err(err) => return JsonEditResult::Unsupported(err),
    };
    let Some(root_members) = root.as_object() else {
        return JsonEditResult::Unsupported(String::from("root JSON value must be an object"));
    };

    let unit_indent = detect_indent(src);
    let multiline = src.contains('\n');

    let Some((_, hooks_member)) = find_member(root_members, "hooks") else {
        let val = render_claude_hooks_object(hook_cmd, unit_indent, multiline);
        let edited = insert_object_member(src, root.span, root_members, "hooks", &val, unit_indent);
        return validate_or_unsupported(edited);
    };

    let Some(hooks_members) = hooks_member.value.as_object() else {
        return JsonEditResult::Unsupported(String::from("`hooks` must be a JSON object"));
    };

    let Some((_, session_start_member)) = find_member(hooks_members, "SessionStart") else {
        let val = render_claude_session_start_array(hook_cmd, unit_indent, multiline);
        let edited = insert_object_member(
            src,
            hooks_member.value.span,
            hooks_members,
            "SessionStart",
            &val,
            unit_indent,
        );
        return validate_or_unsupported(edited);
    };

    let Some(entries) = session_start_member.value.as_array() else {
        return JsonEditResult::Unsupported(String::from(
            "`hooks.SessionStart` must be a JSON array",
        ));
    };

    let mut found_exact = false;
    for entry in entries {
        if is_exact_claude_hook_entry(entry, hook_cmd) {
            found_exact = true;
        } else if entry_contains_siltbed_claude_hook(entry) {
            return JsonEditResult::Conflict(String::from(
                "`hooks.SessionStart` already contains a different Siltbed hook entry",
            ));
        }
    }

    if found_exact {
        return JsonEditResult::Unchanged;
    }

    let entry_text = render_claude_hook_entry(hook_cmd, unit_indent, multiline);
    let edited = append_array_element(
        src,
        session_start_member.value.span,
        entries,
        &entry_text,
        unit_indent,
    );
    validate_or_unsupported(edited)
}

/// Plan removing Siltbed's `SessionStart` hook from `~/.claude/settings.json`
/// when the file was modified after install and cannot be restored verbatim.
pub fn edit_claude_settings_uninstall(src: &str, hook_cmd: &str) -> JsonEditResult {
    let root = match parse_strict_json(src) {
        Ok(node) => node,
        Err(err) => return JsonEditResult::Unsupported(err),
    };
    let Some(root_members) = root.as_object() else {
        return JsonEditResult::Unsupported(String::from("root JSON value must be an object"));
    };
    let Some((hooks_idx, hooks_member)) = find_member(root_members, "hooks") else {
        return JsonEditResult::Unchanged;
    };
    let Some(hooks_members) = hooks_member.value.as_object() else {
        return JsonEditResult::Unsupported(String::from("`hooks` must be a JSON object"));
    };
    let Some((ss_idx, session_start_member)) = find_member(hooks_members, "SessionStart") else {
        return JsonEditResult::Unchanged;
    };
    let Some(entries) = session_start_member.value.as_array() else {
        return JsonEditResult::Unsupported(String::from(
            "`hooks.SessionStart` must be a JSON array",
        ));
    };

    let mut exact_indices = Vec::new();
    let mut partial_entry_idx: Option<usize> = None;

    for (idx, entry) in entries.iter().enumerate() {
        if is_exact_claude_hook_entry(entry, hook_cmd) {
            exact_indices.push(idx);
        } else if find_exact_inner_claude_hooks(entry, hook_cmd).is_some() {
            if partial_entry_idx.is_some() {
                return JsonEditResult::Conflict(String::from(
                    "multiple modified Siltbed hook entries found in `hooks.SessionStart`",
                ));
            }
            partial_entry_idx = Some(idx);
        } else if entry_contains_siltbed_claude_hook(entry) {
            return JsonEditResult::Conflict(String::from(
                "`hooks.SessionStart` contains a Siltbed hook with a different command or timeout",
            ));
        }
    }

    if exact_indices.is_empty() && partial_entry_idx.is_none() {
        return JsonEditResult::Unchanged;
    }

    if let Some(outer_idx) = partial_entry_idx
        && exact_indices.is_empty()
    {
        return remove_inner_claude_hooks(src, outer_idx, hook_cmd);
    }

    // If removing our exact entries empties `SessionStart`, prune empty containers we created.
    if exact_indices.len() == entries.len() && partial_entry_idx.is_none() {
        let edited = if hooks_members.len() == 1 {
            remove_object_member(src, root.span, root_members, hooks_idx)
        } else {
            remove_object_member(src, hooks_member.value.span, hooks_members, ss_idx)
        };
        return validate_or_unsupported(edited);
    }

    remove_outer_claude_hook_entries(src, &exact_indices)
}

fn remove_inner_claude_hooks(src: &str, outer_idx: usize, hook_cmd: &str) -> JsonEditResult {
    let mut edited = src.to_string();
    loop {
        let reparsed = match parse_strict_json(&edited) {
            Ok(n) => n,
            Err(err) => return JsonEditResult::Unsupported(err),
        };
        let Some((inner_span, inner_items, remove_inner)) = reparsed
            .as_object()
            .and_then(|rm| find_member(rm, "hooks"))
            .and_then(|(_, hm)| hm.value.as_object())
            .and_then(|hms| find_member(hms, "SessionStart"))
            .and_then(|(_, ssm)| ssm.value.as_array())
            .and_then(|arr| arr.get(outer_idx))
            .and_then(|entry| find_exact_inner_claude_hooks(entry, hook_cmd))
        else {
            break;
        };
        let Some(&last_idx) = remove_inner.last() else {
            break;
        };
        edited = remove_array_element(&edited, inner_span, inner_items, last_idx);
    }
    validate_or_unsupported(edited)
}

fn remove_outer_claude_hook_entries(src: &str, exact_indices: &[usize]) -> JsonEditResult {
    let mut edited = src.to_string();
    for &idx in exact_indices.iter().rev() {
        let reparsed = match parse_strict_json(&edited) {
            Ok(n) => n,
            Err(err) => return JsonEditResult::Unsupported(err),
        };
        let Some((ss_span, cur_entries)) = reparsed
            .as_object()
            .and_then(|rm| find_member(rm, "hooks"))
            .and_then(|(_, hm)| hm.value.as_object())
            .and_then(|hms| find_member(hms, "SessionStart"))
            .and_then(|(_, ssm)| ssm.value.as_array().map(|a| (ssm.value.span, a)))
        else {
            return JsonEditResult::Unchanged;
        };
        edited = remove_array_element(&edited, ss_span, cur_entries, idx);
    }
    validate_or_unsupported(edited)
}

fn is_json_blank(src: &str) -> bool {
    src.bytes()
        .all(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
}

/// Plan installing Siltbed's MCP server into `~/.gemini/config/mcp_config.json`.
pub fn edit_antigravity_mcp_install(existing: Option<&str>, silt_bin: &str) -> JsonEditResult {
    let Some(src) = existing.filter(|s| !is_json_blank(s)) else {
        let content = render_fresh_antigravity_mcp(silt_bin);
        return validate_or_unsupported(content);
    };

    let root = match parse_strict_json(src) {
        Ok(node) => node,
        Err(err) => return JsonEditResult::Unsupported(err),
    };
    let Some(root_members) = root.as_object() else {
        return JsonEditResult::Unsupported(String::from("root JSON value must be an object"));
    };

    let unit_indent = detect_indent(src);
    let multiline = src.contains('\n');

    let Some((_, servers_member)) = find_member(root_members, "mcpServers") else {
        let val = render_antigravity_servers_object(silt_bin, unit_indent, multiline);
        let edited = insert_object_member(
            src,
            root.span,
            root_members,
            "mcpServers",
            &val,
            unit_indent,
        );
        return validate_or_unsupported(edited);
    };

    let Some(servers_members) = servers_member.value.as_object() else {
        return JsonEditResult::Unsupported(String::from("`mcpServers` must be a JSON object"));
    };

    if let Some((_, existing_siltbed)) = find_member(servers_members, "siltbed") {
        if is_exact_antigravity_siltbed(&existing_siltbed.value, silt_bin) {
            return JsonEditResult::Unchanged;
        }
        return JsonEditResult::Conflict(String::from(
            "`mcpServers.siltbed` already exists with different settings",
        ));
    }

    let entry = render_antigravity_siltbed_object(silt_bin, unit_indent, multiline);
    let edited = insert_object_member(
        src,
        servers_member.value.span,
        servers_members,
        "siltbed",
        &entry,
        unit_indent,
    );
    validate_or_unsupported(edited)
}

/// Plan removing Siltbed's MCP server from `~/.gemini/config/mcp_config.json`
/// when the file was modified after install.
pub fn edit_antigravity_mcp_uninstall(src: &str, silt_bin: &str) -> JsonEditResult {
    if is_json_blank(src) {
        return JsonEditResult::Unchanged;
    }
    let root = match parse_strict_json(src) {
        Ok(node) => node,
        Err(err) => return JsonEditResult::Unsupported(err),
    };
    let Some(root_members) = root.as_object() else {
        return JsonEditResult::Unsupported(String::from("root JSON value must be an object"));
    };
    let Some((servers_idx, servers_member)) = find_member(root_members, "mcpServers") else {
        return JsonEditResult::Unchanged;
    };
    let Some(servers_members) = servers_member.value.as_object() else {
        return JsonEditResult::Unsupported(String::from("`mcpServers` must be a JSON object"));
    };
    let Some((siltbed_idx, existing_siltbed)) = find_member(servers_members, "siltbed") else {
        return JsonEditResult::Unchanged;
    };
    if !is_exact_antigravity_siltbed(&existing_siltbed.value, silt_bin) {
        return JsonEditResult::Conflict(String::from(
            "`mcpServers.siltbed` has different settings; not removing",
        ));
    }

    let edited = if servers_members.len() == 1 {
        remove_object_member(src, root.span, root_members, servers_idx)
    } else {
        remove_object_member(src, servers_member.value.span, servers_members, siltbed_idx)
    };
    validate_or_unsupported(edited)
}

/// Read-only inspection of `~/.claude/settings.json` for `silt doctor`.
///
/// Returns `Ok(Some(command))` if a Siltbed `SessionStart` hook is present,
/// `Ok(None)` if absent, or `Err(reason)` if the file is unreadable/invalid.
pub fn inspect_claude_settings(src: &str) -> Result<Option<String>, String> {
    let root = parse_strict_json(src)?;
    let root_members = root
        .as_object()
        .ok_or_else(|| String::from("root JSON value must be an object"))?;
    let Some((_, hooks_member)) = find_member(root_members, "hooks") else {
        return Ok(None);
    };
    let hooks_members = hooks_member
        .value
        .as_object()
        .ok_or_else(|| String::from("`hooks` must be a JSON object"))?;
    let Some((_, ss_member)) = find_member(hooks_members, "SessionStart") else {
        return Ok(None);
    };
    let entries = ss_member
        .value
        .as_array()
        .ok_or_else(|| String::from("`hooks.SessionStart` must be a JSON array"))?;

    for entry in entries {
        if let Some(cmd) = extract_siltbed_claude_hook_command(entry) {
            return Ok(Some(cmd.to_string()));
        }
    }
    Ok(None)
}

/// Read-only inspection of `mcpServers.siltbed` in a JSON file
/// (`~/.gemini/config/mcp_config.json` or `~/.claude.json`) for `silt doctor`.
pub fn inspect_mcp_servers_siltbed(src: &str) -> Result<Option<(String, Vec<String>)>, String> {
    let root = parse_strict_json(src)?;
    let root_members = root
        .as_object()
        .ok_or_else(|| String::from("root JSON value must be an object"))?;
    let Some((_, servers_member)) = find_member(root_members, "mcpServers") else {
        return Ok(None);
    };
    let servers_members = servers_member
        .value
        .as_object()
        .ok_or_else(|| String::from("`mcpServers` must be a JSON object"))?;
    let Some((_, siltbed_member)) = find_member(servers_members, "siltbed") else {
        return Ok(None);
    };
    let entry_members = siltbed_member
        .value
        .as_object()
        .ok_or_else(|| String::from("`mcpServers.siltbed` must be a JSON object"))?;
    let cmd = find_member(entry_members, "command")
        .and_then(|(_, m)| m.value.as_str())
        .ok_or_else(|| String::from("`mcpServers.siltbed.command` must be a string"))?;
    let mut args = Vec::new();
    if let Some((_, args_member)) = find_member(entry_members, "args") {
        let items = args_member
            .value
            .as_array()
            .ok_or_else(|| String::from("`mcpServers.siltbed.args` must be an array"))?;
        for item in items {
            let s = item
                .as_str()
                .ok_or_else(|| String::from("`mcpServers.siltbed.args` entries must be strings"))?;
            args.push(s.to_string());
        }
    }
    Ok(Some((cmd.to_string(), args)))
}

fn validate_or_unsupported(content: String) -> JsonEditResult {
    match parse_strict_json(&content) {
        Ok(_) => JsonEditResult::Modified(content),
        Err(err) => JsonEditResult::Unsupported(format!("internal validation failed: {err}")),
    }
}

fn is_exact_claude_hook_entry(entry: &JsonNode, hook_cmd: &str) -> bool {
    let Some(members) = entry.as_object() else {
        return false;
    };
    if members.len() != 1 {
        return false;
    }
    let Some((_, hooks_member)) = find_member(members, "hooks") else {
        return false;
    };
    let Some(inner) = hooks_member.value.as_array() else {
        return false;
    };
    if inner.len() != 1 {
        return false;
    }
    inner
        .first()
        .is_some_and(|item| is_exact_claude_inner_hook(item, hook_cmd))
}

fn is_exact_claude_inner_hook(item: &JsonNode, hook_cmd: &str) -> bool {
    let Some(members) = item.as_object() else {
        return false;
    };
    if members.len() != 3 {
        return false;
    }
    let kind_ok =
        find_member(members, "type").and_then(|(_, m)| m.value.as_str()) == Some("command");
    let cmd_ok =
        find_member(members, "command").and_then(|(_, m)| m.value.as_str()) == Some(hook_cmd);
    let timeout_ok = find_member(members, "timeout").and_then(|(_, m)| m.value.as_i64())
        == Some(CLAUDE_HOOK_TIMEOUT);
    kind_ok && cmd_ok && timeout_ok
}

fn find_exact_inner_claude_hooks<'a>(
    entry: &'a JsonNode,
    hook_cmd: &str,
) -> Option<(Span, &'a [JsonNode], Vec<usize>)> {
    let members = entry.as_object()?;
    let (_, hooks_member) = find_member(members, "hooks")?;
    let inner = hooks_member.value.as_array()?;
    let matched: Vec<usize> = inner
        .iter()
        .enumerate()
        .filter(|(_, item)| is_exact_claude_inner_hook(item, hook_cmd))
        .map(|(i, _)| i)
        .collect();
    if matched.is_empty() || matched.len() == inner.len() {
        return None;
    }
    Some((hooks_member.value.span, inner, matched))
}

fn extract_siltbed_claude_hook_command(entry: &JsonNode) -> Option<&str> {
    let members = entry.as_object()?;
    let (_, hooks_member) = find_member(members, "hooks")?;
    let inner = hooks_member.value.as_array()?;
    for item in inner {
        let Some(item_members) = item.as_object() else {
            continue;
        };
        if find_member(item_members, "type").and_then(|(_, m)| m.value.as_str()) != Some("command")
        {
            continue;
        }
        if let Some(cmd) = find_member(item_members, "command").and_then(|(_, m)| m.value.as_str())
            && is_siltbed_hook_command(cmd, "claude_code")
        {
            return Some(cmd);
        }
    }
    None
}

fn entry_contains_siltbed_claude_hook(entry: &JsonNode) -> bool {
    extract_siltbed_claude_hook_command(entry).is_some()
}

fn is_exact_antigravity_siltbed(node: &JsonNode, silt_bin: &str) -> bool {
    let Some(members) = node.as_object() else {
        return false;
    };
    if members.len() != 2 {
        return false;
    }
    let cmd_ok =
        find_member(members, "command").and_then(|(_, m)| m.value.as_str()) == Some(silt_bin);
    let args_ok = find_member(members, "args")
        .and_then(|(_, m)| m.value.as_array())
        .is_some_and(|items| {
            items.len() == 3
                && items.first().and_then(JsonNode::as_str) == Some("mcp")
                && items.get(1).and_then(JsonNode::as_str) == Some("--client")
                && items.get(2).and_then(JsonNode::as_str) == Some("antigravity")
        });
    cmd_ok && args_ok
}

// ---------------------------------------------------------------------------
// Formatting & span-based splicing helpers
// ---------------------------------------------------------------------------

fn json_string_literal(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| String::from("\"\""))
}

fn render_fresh_claude_settings(hook_cmd: &str) -> String {
    let cmd = json_string_literal(hook_cmd);
    format!(
        "{{\n  \"hooks\": {{\n    \"SessionStart\": [\n      {{\n        \"hooks\": [\n          {{\n            \"type\": \"command\",\n            \"command\": {cmd},\n            \"timeout\": {CLAUDE_HOOK_TIMEOUT}\n          }}\n        ]\n      }}\n    ]\n  }}\n}}\n"
    )
}

fn render_claude_hooks_object(hook_cmd: &str, indent: &str, multiline: bool) -> String {
    let ss = render_claude_session_start_array(hook_cmd, indent, multiline);
    if !multiline {
        return format!("{{\"SessionStart\":{ss}}}");
    }
    let body = indent_tail(&ss, indent);
    format!("{{\n{indent}\"SessionStart\": {body}\n}}")
}

fn render_claude_session_start_array(hook_cmd: &str, indent: &str, multiline: bool) -> String {
    let entry = render_claude_hook_entry(hook_cmd, indent, multiline);
    if !multiline {
        return format!("[{entry}]");
    }
    let body = indent_tail(&entry, indent);
    format!("[\n{indent}{body}\n]")
}

fn render_claude_hook_entry(hook_cmd: &str, indent: &str, multiline: bool) -> String {
    let cmd = json_string_literal(hook_cmd);
    if !multiline {
        return format!(
            "{{\"hooks\":[{{\"type\":\"command\",\"command\":{cmd},\"timeout\":{CLAUDE_HOOK_TIMEOUT}}}]}}"
        );
    }
    let i1 = indent;
    let i2 = format!("{indent}{indent}");
    let i3 = format!("{indent}{indent}{indent}");
    format!(
        "{{\n{i1}\"hooks\": [\n{i2}{{\n{i3}\"type\": \"command\",\n{i3}\"command\": {cmd},\n{i3}\"timeout\": {CLAUDE_HOOK_TIMEOUT}\n{i2}}}\n{i1}]\n}}"
    )
}

fn render_fresh_antigravity_mcp(silt_bin: &str) -> String {
    let cmd = json_string_literal(silt_bin);
    format!(
        "{{\n  \"mcpServers\": {{\n    \"siltbed\": {{\n      \"command\": {cmd},\n      \"args\": [\n        \"mcp\",\n        \"--client\",\n        \"antigravity\"\n      ]\n    }}\n  }}\n}}\n"
    )
}

fn render_antigravity_servers_object(silt_bin: &str, indent: &str, multiline: bool) -> String {
    let entry = render_antigravity_siltbed_object(silt_bin, indent, multiline);
    if !multiline {
        return format!("{{\"siltbed\":{entry}}}");
    }
    let body = indent_tail(&entry, indent);
    format!("{{\n{indent}\"siltbed\": {body}\n}}")
}

fn render_antigravity_siltbed_object(silt_bin: &str, indent: &str, multiline: bool) -> String {
    let cmd = json_string_literal(silt_bin);
    if !multiline {
        return format!("{{\"command\":{cmd},\"args\":[\"mcp\",\"--client\",\"antigravity\"]}}");
    }
    let i1 = indent;
    let i2 = format!("{indent}{indent}");
    format!(
        "{{\n{i1}\"command\": {cmd},\n{i1}\"args\": [\n{i2}\"mcp\",\n{i2}\"--client\",\n{i2}\"antigravity\"\n{i1}]\n}}"
    )
}

fn detect_indent(src: &str) -> &str {
    for line in src.lines().skip(1) {
        let prefix_len = line
            .bytes()
            .take_while(|b| *b == b' ' || *b == b'\t')
            .count();
        if prefix_len > 0 && prefix_len < line.len() {
            return line.get(..prefix_len).unwrap_or("  ");
        }
    }
    "  "
}

fn line_indent_at(src: &str, pos: usize) -> &str {
    let prefix = src.get(..pos).unwrap_or("");
    let line_start = prefix.rfind('\n').map_or(0, |idx| idx + 1);
    let line_prefix = prefix.get(line_start..).unwrap_or("");
    let ws_len = line_prefix
        .bytes()
        .take_while(|b| *b == b' ' || *b == b'\t')
        .count();
    line_prefix.get(..ws_len).unwrap_or("")
}

fn indent_tail(text: &str, prefix: &str) -> String {
    if prefix.is_empty() || !text.contains('\n') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len() + prefix.len() * 4);
    for (idx, line) in text.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
            out.push_str(prefix);
        }
        out.push_str(line);
    }
    out
}

fn insert_object_member(
    src: &str,
    obj_span: Span,
    members: &[JsonMember],
    key: &str,
    rendered_value: &str,
    unit_indent: &str,
) -> String {
    let key_lit = json_string_literal(key);
    let container_slice = src.get(obj_span.start..obj_span.end).unwrap_or("");
    let file_multiline = src.contains('\n');

    if let Some(last) = members.last() {
        let insertion = if container_slice.contains('\n') {
            let item_indent = line_indent_at(src, last.span.start);
            let indented_val = indent_tail(rendered_value, item_indent);
            format!(",\n{item_indent}{key_lit}: {indented_val}")
        } else {
            format!(",{key_lit}:{rendered_value}")
        };
        let mut out = String::with_capacity(src.len() + insertion.len());
        out.push_str(src.get(..last.span.end).unwrap_or(""));
        out.push_str(&insertion);
        out.push_str(src.get(last.span.end..).unwrap_or(""));
        out
    } else {
        // Empty object `{}` (possibly with internal whitespace).
        let open_end = obj_span.start + 1;
        let close_start = obj_span.end.saturating_sub(1);
        let replacement = if file_multiline {
            let base_indent = line_indent_at(src, obj_span.start);
            let item_indent = format!("{base_indent}{unit_indent}");
            let indented_val = indent_tail(rendered_value, &item_indent);
            format!("\n{item_indent}{key_lit}: {indented_val}\n{base_indent}")
        } else {
            format!("{key_lit}:{rendered_value}")
        };
        let mut out = String::with_capacity(src.len() + replacement.len());
        out.push_str(src.get(..open_end).unwrap_or(""));
        out.push_str(&replacement);
        out.push_str(src.get(close_start..).unwrap_or(""));
        out
    }
}

fn append_array_element(
    src: &str,
    arr_span: Span,
    items: &[JsonNode],
    rendered_item: &str,
    unit_indent: &str,
) -> String {
    let container_slice = src.get(arr_span.start..arr_span.end).unwrap_or("");
    let file_multiline = src.contains('\n');

    if let Some(last) = items.last() {
        let insertion = if container_slice.contains('\n') {
            let item_indent = line_indent_at(src, last.span.start);
            let indented_item = indent_tail(rendered_item, item_indent);
            format!(",\n{item_indent}{indented_item}")
        } else {
            format!(",{rendered_item}")
        };
        let mut out = String::with_capacity(src.len() + insertion.len());
        out.push_str(src.get(..last.span.end).unwrap_or(""));
        out.push_str(&insertion);
        out.push_str(src.get(last.span.end..).unwrap_or(""));
        out
    } else {
        let open_end = arr_span.start + 1;
        let close_start = arr_span.end.saturating_sub(1);
        let replacement = if file_multiline {
            let base_indent = line_indent_at(src, arr_span.start);
            let item_indent = format!("{base_indent}{unit_indent}");
            let indented_item = indent_tail(rendered_item, &item_indent);
            format!("\n{item_indent}{indented_item}\n{base_indent}")
        } else {
            rendered_item.to_string()
        };
        let mut out = String::with_capacity(src.len() + replacement.len());
        out.push_str(src.get(..open_end).unwrap_or(""));
        out.push_str(&replacement);
        out.push_str(src.get(close_start..).unwrap_or(""));
        out
    }
}

fn remove_object_member(src: &str, obj_span: Span, members: &[JsonMember], idx: usize) -> String {
    let spans: Vec<Span> = members.iter().map(|m| m.span).collect();
    remove_sequence_item(src, obj_span, &spans, idx)
}

fn remove_array_element(src: &str, arr_span: Span, items: &[JsonNode], idx: usize) -> String {
    let spans: Vec<Span> = items.iter().map(|i| i.span).collect();
    remove_sequence_item(src, arr_span, &spans, idx)
}

fn remove_sequence_item(src: &str, container: Span, items: &[Span], idx: usize) -> String {
    let Some(target) = items.get(idx).copied() else {
        return src.to_string();
    };
    let (cut_start, cut_end) = if items.len() == 1 {
        (container.start + 1, container.end.saturating_sub(1))
    } else if let Some(next) = items.get(idx + 1) {
        (target.start, next.start)
    } else if let Some(prev) = idx.checked_sub(1).and_then(|i| items.get(i)) {
        (prev.end, target.end)
    } else {
        return src.to_string();
    };
    let mut out = String::with_capacity(src.len());
    out.push_str(src.get(..cut_start).unwrap_or(""));
    out.push_str(src.get(cut_end..).unwrap_or(""));
    out
}

// ---------------------------------------------------------------------------
// Strict RFC 8259 parser with byte spans & duplicate-key detection
// ---------------------------------------------------------------------------

fn parse_strict_json(src: &str) -> Result<JsonNode, String> {
    let mut parser = StrictJsonParser {
        src,
        bytes: src.as_bytes(),
        pos: 0,
    };
    parser.skip_ws();
    let node = parser.parse_value(0)?;
    parser.skip_ws();
    if parser.pos != parser.bytes.len() {
        return Err(format!("trailing characters at byte {}", parser.pos));
    }
    Ok(node)
}

struct StrictJsonParser<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl StrictJsonParser<'_> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while let Some(b) = self.peek() {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn parse_value(&mut self, depth: usize) -> Result<JsonNode, String> {
        if depth > MAX_JSON_DEPTH {
            return Err(String::from("JSON nesting depth exceeds limit"));
        }
        self.skip_ws();
        let Some(b) = self.peek() else {
            return Err(format!("unexpected end of JSON at byte {}", self.pos));
        };
        match b {
            b'{' => self.parse_object(depth + 1),
            b'[' => self.parse_array(depth + 1),
            b'"' => self.parse_string_node(),
            b't' => self.parse_literal("true", JsonKind::Bool),
            b'f' => self.parse_literal("false", JsonKind::Bool),
            b'n' => self.parse_literal("null", JsonKind::Null),
            b'-' | b'0'..=b'9' => self.parse_number(),
            b'/' => Err(format!("comments are not valid JSON (byte {})", self.pos)),
            _ => Err(format!("unexpected byte at offset {}", self.pos)),
        }
    }

    fn parse_literal(&mut self, lit: &str, kind: JsonKind) -> Result<JsonNode, String> {
        let start = self.pos;
        let end = start + lit.len();
        if self.src.get(start..end) == Some(lit) {
            self.pos = end;
            Ok(JsonNode {
                span: Span { start, end },
                kind,
            })
        } else {
            Err(format!("invalid literal at byte {start}"))
        }
    }

    fn parse_object(&mut self, depth: usize) -> Result<JsonNode, String> {
        let start = self.pos;
        self.pos += 1; // '{'
        self.skip_ws();

        let mut members = Vec::new();
        let mut seen_keys = HashSet::new();

        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(JsonNode {
                span: Span {
                    start,
                    end: self.pos,
                },
                kind: JsonKind::Object(members),
            });
        }

        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err(format!("expected object key string at byte {}", self.pos));
            }
            let key_start = self.pos;
            let key = self.parse_string_raw()?;
            if !seen_keys.insert(key.clone()) {
                return Err(format!("duplicate JSON key at byte {key_start}"));
            }
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(format!("expected ':' at byte {}", self.pos));
            }
            self.pos += 1;
            let value = self.parse_value(depth)?;
            let member_span = Span {
                start: key_start,
                end: value.span.end,
            };
            members.push(JsonMember {
                key,
                value,
                span: member_span,
            });
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(JsonNode {
                        span: Span {
                            start,
                            end: self.pos,
                        },
                        kind: JsonKind::Object(members),
                    });
                }
                _ => return Err(format!("expected ',' or '}}' at byte {}", self.pos)),
            }
        }
    }

    fn parse_array(&mut self, depth: usize) -> Result<JsonNode, String> {
        let start = self.pos;
        self.pos += 1; // '['
        self.skip_ws();

        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(JsonNode {
                span: Span {
                    start,
                    end: self.pos,
                },
                kind: JsonKind::Array(items),
            });
        }

        loop {
            let value = self.parse_value(depth)?;
            items.push(value);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b']') => {
                    self.pos += 1;
                    return Ok(JsonNode {
                        span: Span {
                            start,
                            end: self.pos,
                        },
                        kind: JsonKind::Array(items),
                    });
                }
                _ => return Err(format!("expected ',' or ']' at byte {}", self.pos)),
            }
        }
    }

    fn parse_string_node(&mut self) -> Result<JsonNode, String> {
        let start = self.pos;
        let value = self.parse_string_raw()?;
        Ok(JsonNode {
            span: Span {
                start,
                end: self.pos,
            },
            kind: JsonKind::String(value),
        })
    }

    fn parse_string_raw(&mut self) -> Result<String, String> {
        if self.peek() != Some(b'"') {
            return Err(format!("expected '\"' at byte {}", self.pos));
        }
        self.pos += 1;
        let mut out = String::new();
        while let Some(b) = self.peek() {
            match b {
                b'"' => {
                    self.pos += 1;
                    return Ok(out);
                }
                b'\\' => {
                    self.pos += 1;
                    let esc = self
                        .peek()
                        .ok_or_else(|| format!("unterminated escape at byte {}", self.pos))?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000C}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let code = self.parse_hex4()?;
                            if (0xD800..=0xDBFF).contains(&code) {
                                // High surrogate must be followed by `\uXXXX` low surrogate.
                                if self.src.get(self.pos..self.pos + 2) != Some("\\u") {
                                    return Err(format!(
                                        "unpaired high surrogate at byte {}",
                                        self.pos
                                    ));
                                }
                                self.pos += 2;
                                let low = self.parse_hex4()?;
                                if !(0xDC00..=0xDFFF).contains(&low) {
                                    return Err(format!(
                                        "invalid low surrogate at byte {}",
                                        self.pos
                                    ));
                                }
                                let combined = 0x1_0000
                                    + ((u32::from(code) - 0xD800) << 10)
                                    + (u32::from(low) - 0xDC00);
                                let ch = char::from_u32(combined).ok_or_else(|| {
                                    format!("invalid unicode scalar at byte {}", self.pos)
                                })?;
                                out.push(ch);
                            } else if (0xDC00..=0xDFFF).contains(&code) {
                                return Err(format!("unpaired low surrogate at byte {}", self.pos));
                            } else {
                                let ch = char::from_u32(u32::from(code)).ok_or_else(|| {
                                    format!("invalid unicode escape at byte {}", self.pos)
                                })?;
                                out.push(ch);
                            }
                        }
                        _ => return Err(format!("invalid escape at byte {}", self.pos - 1)),
                    }
                }
                0x00..=0x1F => {
                    return Err(format!(
                        "unescaped control character in string at byte {}",
                        self.pos
                    ));
                }
                _ => {
                    let rest = self
                        .src
                        .get(self.pos..)
                        .ok_or_else(|| format!("invalid UTF-8 boundary at byte {}", self.pos))?;
                    let ch = rest
                        .chars()
                        .next()
                        .ok_or_else(|| format!("unterminated string at byte {}", self.pos))?;
                    out.push(ch);
                    self.pos += ch.len_utf8();
                }
            }
        }
        Err(format!("unterminated JSON string at byte {}", self.pos))
    }

    fn parse_hex4(&mut self) -> Result<u16, String> {
        let hex = self
            .src
            .get(self.pos..self.pos + 4)
            .ok_or_else(|| format!("truncated \\u escape at byte {}", self.pos))?;
        if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("invalid hex digits at byte {}", self.pos));
        }
        let val = u16::from_str_radix(hex, 16)
            .map_err(|_| format!("invalid \\u escape at byte {}", self.pos))?;
        self.pos += 4;
        Ok(val)
    }

    fn parse_number(&mut self) -> Result<JsonNode, String> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => {
                self.pos += 1;
            }
            Some(b'1'..=b'9') => {
                self.pos += 1;
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err(format!("invalid number at byte {start}")),
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(format!("invalid fractional number at byte {}", self.pos));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(format!("invalid exponent at byte {}", self.pos));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        let end = self.pos;
        let raw = self.src.get(start..end).unwrap_or("").to_string();
        Ok(JsonNode {
            span: Span { start, end },
            kind: JsonKind::Number(raw),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_settings_preserves_order_and_raw_formatting() {
        let existing = r#"{
  "z_last": 1.00,
  "a_first": "keep\u0020exact",
  "hooks": {
    "PreToolUse": [{"matcher": "Bash", "hooks": []}],
    "SessionStart": [
      {"matcher": "compact", "hooks": [{"type": "command", "command": "echo hi"}]}
    ]
  },
  "m_middle": true
}
"#;
        let cmd = "/Users/u/.siltbed/bin/silt hook session-start --client claude_code";
        let JsonEditResult::Modified(updated) = edit_claude_settings_install(Some(existing), cmd)
        else {
            panic!("expected Modified");
        };

        // Untouched sibling keys stay verbatim and in original order.
        let z_pos = updated.find("\"z_last\": 1.00").expect("z_last verbatim");
        let a_pos = updated
            .find("\"a_first\": \"keep\\u0020exact\"")
            .expect("a_first verbatim");
        let pre_pos = updated
            .find("\"PreToolUse\": [{\"matcher\": \"Bash\", \"hooks\": []}]")
            .expect("PreToolUse verbatim");
        let m_pos = updated
            .find("\"m_middle\": true")
            .expect("m_middle verbatim");
        assert!(z_pos < a_pos && a_pos < pre_pos && pre_pos < m_pos);
        assert!(updated.contains("\"timeout\": 5"));
        assert!(!updated.contains("\"matcher\": \"\""));

        // Re-running is idempotent.
        assert_eq!(
            edit_claude_settings_install(Some(&updated), cmd),
            JsonEditResult::Unchanged
        );

        // Uninstalling removes only Siltbed's entry and leaves siblings intact.
        let JsonEditResult::Modified(reverted) = edit_claude_settings_uninstall(&updated, cmd)
        else {
            panic!("expected Modified on uninstall");
        };
        assert_eq!(reverted, existing);
    }

    #[test]
    fn rejects_comments_duplicate_keys_and_wrong_types() {
        let cmd = "/tmp/silt hook session-start --client claude_code";
        let with_comment = "{\n  // comment\n  \"a\": 1\n}\n";
        assert!(matches!(
            edit_claude_settings_install(Some(with_comment), cmd),
            JsonEditResult::Unsupported(_)
        ));

        let with_dup = r#"{"a": 1, "a": 2}"#;
        assert!(matches!(
            edit_claude_settings_install(Some(with_dup), cmd),
            JsonEditResult::Unsupported(_)
        ));

        let nested_dup = r#"{"outer": {"k": 1, "k": 2}}"#;
        assert!(matches!(
            edit_antigravity_mcp_install(Some(nested_dup), "/tmp/silt"),
            JsonEditResult::Unsupported(_)
        ));

        let wrong_type = r#"{"hooks": {"SessionStart": "not-an-array"}}"#;
        assert!(matches!(
            edit_claude_settings_install(Some(wrong_type), cmd),
            JsonEditResult::Unsupported(_)
        ));
    }

    #[test]
    fn antigravity_install_conflict_and_uninstall_preserve_siblings() {
        let existing = "{\n  \"other\": 1,\n  \"mcpServers\": {\n    \"zeta\": {\"command\": \"z\"},\n    \"alpha\": {\"command\": \"a\"}\n  }\n}\n";
        let bin = "/tmp/my dir/.siltbed/bin/silt";
        let JsonEditResult::Modified(updated) = edit_antigravity_mcp_install(Some(existing), bin)
        else {
            panic!("expected Modified");
        };
        let zeta_pos = updated.find("\"zeta\": {\"command\": \"z\"}").unwrap();
        let alpha_pos = updated.find("\"alpha\": {\"command\": \"a\"}").unwrap();
        let silt_pos = updated.find("\"siltbed\":").unwrap();
        assert!(zeta_pos < alpha_pos && alpha_pos < silt_pos);

        // Idempotent repeat.
        assert_eq!(
            edit_antigravity_mcp_install(Some(&updated), bin),
            JsonEditResult::Unchanged
        );

        // Conflict when different command exists under `siltbed`.
        assert!(matches!(
            edit_antigravity_mcp_install(Some(&updated), "/other/silt"),
            JsonEditResult::Conflict(_)
        ));

        // Uninstall after user edits elsewhere removes only `siltbed`.
        let JsonEditResult::Modified(removed) = edit_antigravity_mcp_uninstall(&updated, bin)
        else {
            panic!("expected Modified on uninstall");
        };
        assert_eq!(removed, existing);
    }

    #[test]
    fn antigravity_empty_and_whitespace_files_are_treated_as_empty_object() {
        let bin = "/tmp/.siltbed/bin/silt";
        for blank in ["", "   \n\t\r\n  "] {
            let JsonEditResult::Modified(installed) =
                edit_antigravity_mcp_install(Some(blank), bin)
            else {
                panic!("expected Modified for blank input {blank:?}");
            };
            assert!(installed.contains("\"mcpServers\""));
            assert!(installed.contains("\"siltbed\""));
            assert_eq!(
                edit_antigravity_mcp_install(Some(&installed), bin),
                JsonEditResult::Unchanged
            );
            assert_eq!(
                edit_antigravity_mcp_uninstall(blank, bin),
                JsonEditResult::Unchanged
            );
        }
    }
}
