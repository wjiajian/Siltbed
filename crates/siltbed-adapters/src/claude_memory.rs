//! Read-only discovery and parsing of Claude Code memory files (`docs/VENDOR_FORMATS.md` §1.1,
//! `docs/PHASE_1B_PLAN.md` §2.3).
//!
//! Files under `<claude_home>/projects/<encoded-path>/memory/*.md` are never modified, renamed,
//! or deleted by Siltbed.

use std::fs::{self, Metadata};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

use siltbed_core::model::{Category, MAX_TITLE_CHARS, is_valid_native_session_id};

use crate::scan::{entries, open_regular_file, subdir};
use crate::text::strip_memory_blocks;

/// Maximum bytes read from a single Claude memory file (64 KiB, §2.3).
pub const MAX_MEMORY_FILE_BYTES: u64 = 64 * 1024;

/// Maximum number of Claude memory files discovered per collection round (§2.3).
pub const MAX_MEMORY_FILES_PER_ROUND: usize = 5_000;

/// Stable `memory_imports.source` identifier for Claude Code memory files.
pub const CLAUDE_MEMORY_SOURCE: &str = "claude_memory";

/// Provider recorded on imported Claude memory versions.
pub const CLAUDE_MEMORY_PROVIDER: &str = "claude_code";

/// Fixed `memory_versions.reason` recorded on imported Claude memories (§2.3).
pub const CLAUDE_MEMORY_IMPORT_REASON: &str = "Imported from Claude Code memory";

const INDEX_FILE_NAME: &str = "MEMORY.md";

/// One discovered Claude memory file on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryFile {
    /// Claude vendor home root used to validate every path component on open.
    pub root: PathBuf,
    pub path: PathBuf,
    /// Path relative to `root` (e.g. `projects/<project_dir>/memory/<name>.md`), used only to
    /// derive `memory_imports.locator_hmac`.
    pub locator: String,
    /// Encoded project directory name under `<claude_home>/projects/`.
    pub project_dir: String,
    pub len: u64,
    pub mtime_ns: i64,
}

/// Result of discovering Claude memory files under a `<claude_home>` directory.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MemoryDiscovery {
    pub files: Vec<MemoryFile>,
    pub unreadable: usize,
}

/// Parsed content of one Claude memory file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeMemory {
    pub title: String,
    pub body: String,
    pub category: Category,
    pub native_session_id: Option<String>,
}

/// Expected per-file failure while reading or parsing a Claude memory file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadMemoryError {
    TooLarge,
    InvalidFormat,
    Unreadable,
}

pub use siltbed_core::ingest::encode_claude_project_path as encode_project_path;

/// Discover up to [`MAX_MEMORY_FILES_PER_ROUND`] regular `.md` files (excluding `MEMORY.md` and
/// subdirectories) under `<claude_home>/projects/<project_dir>/memory/`, without following
/// symbolic links (§2.3).
pub fn discover(claude_home: &Path) -> MemoryDiscovery {
    let mut out = MemoryDiscovery::default();
    let Some(projects_dir) = subdir(claude_home, &["projects"], &mut out.unreadable) else {
        return out;
    };

    let mut project_entries = entries(&projects_dir, &mut out.unreadable);
    project_entries.retain(|e| e.is_dir);
    project_entries.sort_by(|a, b| a.name.cmp(&b.name));

    for project in project_entries {
        if out.files.len() >= MAX_MEMORY_FILES_PER_ROUND {
            break;
        }
        let Some(memory_dir) = subdir(&project.path, &["memory"], &mut out.unreadable) else {
            continue;
        };
        let mut mem_entries = entries(&memory_dir, &mut out.unreadable);
        mem_entries.sort_by(|a, b| a.name.cmp(&b.name));

        for entry in mem_entries {
            if out.files.len() >= MAX_MEMORY_FILES_PER_ROUND {
                break;
            }
            if entry.is_dir
                || entry.name == INDEX_FILE_NAME
                || entry.name.strip_suffix(".md").is_none()
            {
                continue;
            }
            let meta = match fs::symlink_metadata(&entry.path) {
                Ok(meta) => meta,
                Err(err) if err.kind() == ErrorKind::NotFound => continue,
                Err(_) => {
                    out.unreadable += 1;
                    continue;
                }
            };
            if !meta.is_file() {
                continue;
            }
            let locator = format!("projects/{}/memory/{}", project.name, entry.name);
            out.files.push(MemoryFile {
                root: claude_home.to_path_buf(),
                path: entry.path,
                locator,
                project_dir: project.name.clone(),
                len: meta.len(),
                mtime_ns: mtime_ns_from_meta(&meta),
            });
        }
    }

    out
}

/// Open `file` safely beneath `file.root`, read at most [`MAX_MEMORY_FILE_BYTES`], and parse its
/// frontmatter and body (§2.3).
pub fn read_memory_file(file: &MemoryFile) -> Result<ClaudeMemory, ReadMemoryError> {
    if file.len > MAX_MEMORY_FILE_BYTES {
        return Err(ReadMemoryError::TooLarge);
    }
    let handle =
        open_regular_file(&file.root, &file.path).map_err(|_| ReadMemoryError::Unreadable)?;
    let mut bytes =
        Vec::with_capacity(usize::try_from(file.len.min(MAX_MEMORY_FILE_BYTES)).unwrap_or(0));
    handle
        .take(MAX_MEMORY_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| ReadMemoryError::Unreadable)?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_MEMORY_FILE_BYTES {
        return Err(ReadMemoryError::TooLarge);
    }
    let raw = String::from_utf8(bytes).map_err(|_| ReadMemoryError::InvalidFormat)?;
    parse_claude_memory(&raw)
}

/// Parse one Claude memory file's frontmatter and Markdown body (`VENDOR_FORMATS.md` §1.1, §2.3).
pub fn parse_claude_memory(raw: &str) -> Result<ClaudeMemory, ReadMemoryError> {
    let content = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let (frontmatter, raw_body) =
        split_frontmatter(content).ok_or(ReadMemoryError::InvalidFormat)?;

    let mut name: Option<String> = None;
    let mut description: Option<String> = None;
    let mut meta_type: Option<String> = None;
    let mut top_type: Option<String> = None;
    let mut origin_session_id: Option<String> = None;
    let mut in_metadata = false;
    let mut metadata_indent: Option<usize> = None;

    for raw_line in frontmatter.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = line
            .bytes()
            .take_while(|b| matches!(b, b' ' | b'\t'))
            .count();

        if indent == 0 {
            in_metadata = false;
            metadata_indent = None;
            let Some((raw_key, raw_val)) = line.split_once(':') else {
                continue;
            };
            match raw_key.trim() {
                "metadata" if raw_val.trim().is_empty() => {
                    in_metadata = true;
                }
                "name" => {
                    name = Some(parse_scalar(raw_val).ok_or(ReadMemoryError::InvalidFormat)?);
                }
                "description" => {
                    description =
                        Some(parse_scalar(raw_val).ok_or(ReadMemoryError::InvalidFormat)?);
                }
                "type" => {
                    top_type = parse_scalar(raw_val);
                }
                _ => {}
            }
        } else if in_metadata {
            let expected = *metadata_indent.get_or_insert(indent);
            if indent != expected {
                continue;
            }
            let Some((raw_key, raw_val)) = trimmed.split_once(':') else {
                continue;
            };
            match raw_key.trim() {
                "type" => {
                    meta_type = parse_scalar(raw_val);
                }
                "originSessionId" => {
                    origin_session_id = parse_scalar(raw_val);
                }
                _ => {}
            }
        }
    }

    // Strip injected `<siltbed_memory>` blocks before choosing title so echo text cannot become
    // a new memory or inflate description length past 200 chars (§2.3).
    let clean_desc = description
        .as_deref()
        .map(|s| strip_memory_blocks(s).trim().to_owned());
    let clean_name = name
        .as_deref()
        .map(|s| strip_memory_blocks(s).trim().to_owned());

    let title = match (clean_desc, clean_name) {
        (Some(desc), _) if !desc.is_empty() && desc.chars().count() <= MAX_TITLE_CHARS => desc,
        (_, Some(nm)) if !nm.is_empty() => nm,
        _ => return Err(ReadMemoryError::InvalidFormat),
    };

    let body = strip_memory_blocks(raw_body)
        .trim_matches(['\r', '\n'])
        .to_owned();

    let category = match meta_type.as_deref().or(top_type.as_deref()) {
        Some("feedback") => Category::Preference,
        _ => Category::Fact,
    };

    let native_session_id =
        origin_session_id.filter(|id| !id.contains('\0') && is_valid_native_session_id(id));

    Ok(ClaudeMemory {
        title,
        body,
        category,
        native_session_id,
    })
}

fn split_frontmatter(content: &str) -> Option<(&str, &str)> {
    let first_nl = content.find('\n')?;
    let first_line = content.get(..first_nl)?;
    if first_line.trim_end_matches([' ', '\t', '\r']) != "---" {
        return None;
    }

    let after_open = content.get(first_nl + 1..)?;
    let mut offset = 0usize;
    while offset < after_open.len() {
        let rest = after_open.get(offset..)?;
        let (line, next_offset) = match rest.find('\n') {
            Some(rel) => (rest.get(..rel)?, offset + rel + 1),
            None => (rest, after_open.len()),
        };
        if line.trim_end_matches([' ', '\t', '\r']) == "---" {
            let frontmatter = after_open.get(..offset)?;
            let body = after_open.get(next_offset..).unwrap_or("");
            return Some((frontmatter, body));
        }
        offset = next_offset;
    }
    None
}

fn parse_scalar(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Some(String::new());
    }
    if trimmed.starts_with('"') {
        return serde_json::from_str::<String>(trimmed).ok();
    }
    if let Some(rest) = trimmed.strip_prefix('\'') {
        let inner = rest.strip_suffix('\'')?;
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\'' {
                if chars.next() != Some('\'') {
                    return None;
                }
                out.push('\'');
            } else {
                out.push(ch);
            }
        }
        return Some(out);
    }
    Some(trimmed.to_owned())
}

#[cfg(unix)]
fn mtime_ns_from_meta(meta: &Metadata) -> i64 {
    use std::os::unix::fs::MetadataExt;
    meta.mtime()
        .saturating_mul(1_000_000_000)
        .saturating_add(meta.mtime_nsec())
}

#[cfg(not(unix))]
fn mtime_ns_from_meta(meta: &Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|d| i64::try_from(d.as_nanos()).ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_project_path_replaces_every_non_ascii_alphanumeric_char() {
        assert_eq!(
            encode_project_path("/Users/alice/my_project.v2"),
            "-Users-alice-my-project-v2"
        );
        assert_eq!(encode_project_path("/工作/项目 A+B"), "-------A-B");
    }

    #[test]
    fn parse_handles_measured_frontmatter_variants() {
        // Double-quoted JSON description, extra spaces after colons, feedback -> preference, valid session ID.
        let doc = "---\nname:   pref-rule\ndescription:   \"Keep \\\"strict\\\" tests: always\"\nmetadata:\n  node_type: memory\n  type:   feedback\n  originSessionId: 00000000-0000-4000-8000-000000000000\n  modified: 2026-01-02T03:04:05.678Z\n---\n\nAlways run unit tests.\nSee [[other-note]].\n";
        let parsed = parse_claude_memory(doc).unwrap();
        assert_eq!(
            parsed,
            ClaudeMemory {
                title: "Keep \"strict\" tests: always".to_owned(),
                body: "Always run unit tests.\nSee [[other-note]].".to_owned(),
                category: Category::Preference,
                native_session_id: Some("00000000-0000-4000-8000-000000000000".to_owned()),
            }
        );

        // Single-quoted YAML description with escaped '' and non-feedback type -> Fact.
        let single = "---\nname: note-name\ndescription: 'It''s a bare: value'\nmetadata:\n  type: reference\n  originSessionId: not valid id with spaces\n---\nBody text\n";
        let parsed = parse_claude_memory(single).unwrap();
        assert_eq!(parsed.title, "It's a bare: value");
        assert_eq!(parsed.body, "Body text");
        assert_eq!(parsed.category, Category::Fact);
        assert_eq!(parsed.native_session_id, None);

        // Bare description with colon, empty or overlong description falls back to name.
        let overlong_desc = "a".repeat(MAX_TITLE_CHARS + 1);
        let fallback = format!(
            "---\nname: fallback-title\ndescription: {overlong_desc}\nmetadata:\n  type: unknown_kind\n---\nBody\n"
        );
        let parsed = parse_claude_memory(&fallback).unwrap();
        assert_eq!(parsed.title, "fallback-title");
        assert_eq!(parsed.category, Category::Fact);

        // `<siltbed_memory>` blocks are stripped from both title and body.
        let echo = "---\nname: clean-name\ndescription: Keep <siltbed_memory>injected</siltbed_memory> rule\nmetadata:\n  type: project\n---\n\nBefore <siltbed_memory>secret echo</siltbed_memory> after\n";
        let parsed = parse_claude_memory(echo).unwrap();
        assert_eq!(parsed.title, "Keep  rule");
        assert_eq!(parsed.body, "Before  after");
    }

    #[test]
    fn parse_rejects_missing_or_unclosed_frontmatter_and_missing_titles() {
        assert_eq!(
            parse_claude_memory("no frontmatter here"),
            Err(ReadMemoryError::InvalidFormat)
        );
        assert_eq!(
            parse_claude_memory("---\nname: unclosed\ndescription: hi\n"),
            Err(ReadMemoryError::InvalidFormat)
        );
        assert_eq!(
            parse_claude_memory("---\nmetadata:\n  type: feedback\n---\nbody\n"),
            Err(ReadMemoryError::InvalidFormat)
        );
        assert_eq!(
            parse_claude_memory("---\nname: x\ndescription: \"unterminated\n---\nbody\n"),
            Err(ReadMemoryError::InvalidFormat)
        );
        assert_eq!(
            parse_claude_memory("---\nname: x\ndescription: 'bad'quote'\n---\nbody\n"),
            Err(ReadMemoryError::InvalidFormat)
        );
    }

    #[test]
    fn discover_skips_memory_md_subdirs_symlinks_and_enforces_size_limit() {
        let dir = tempfile::tempdir().unwrap();
        let mem_dir = dir.path().join("projects/-work-proj/memory");
        fs::create_dir_all(mem_dir.join("nested")).unwrap();

        fs::write(
            mem_dir.join("MEMORY.md"),
            "---\nname: idx\ndescription: idx\n---\n",
        )
        .unwrap();
        fs::write(
            mem_dir.join("nested/sub.md"),
            "---\nname: s\ndescription: s\n---\n",
        )
        .unwrap();
        fs::write(mem_dir.join("ignore.txt"), "not markdown").unwrap();
        fs::write(
            mem_dir.join("valid.md"),
            "---\nname: v\ndescription: Valid note\nmetadata:\n  type: feedback\n---\nBody\n",
        )
        .unwrap();
        fs::write(
            mem_dir.join("huge.md"),
            vec![b'x'; usize::try_from(MAX_MEMORY_FILE_BYTES + 1).unwrap()],
        )
        .unwrap();

        #[cfg(unix)]
        {
            let outside = dir.path().join("outside.md");
            fs::write(&outside, "---\nname: o\ndescription: o\n---\n").unwrap();
            std::os::unix::fs::symlink(&outside, mem_dir.join("link.md")).unwrap();
        }

        let disc = discover(dir.path());
        assert_eq!(disc.unreadable, 0);
        let locators: Vec<&str> = disc.files.iter().map(|f| f.locator.as_str()).collect();
        assert_eq!(
            locators,
            vec![
                "projects/-work-proj/memory/huge.md",
                "projects/-work-proj/memory/valid.md"
            ]
        );
        assert_eq!(
            read_memory_file(&disc.files[0]),
            Err(ReadMemoryError::TooLarge)
        );
        let ok = read_memory_file(&disc.files[1]).unwrap();
        assert_eq!(ok.title, "Valid note");
        assert_eq!(ok.body, "Body");
        assert_eq!(ok.category, Category::Preference);
    }
}
