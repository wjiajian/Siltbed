//! Shared local-agent sample dry-run probe, program file fingerprinting, and bounded per-call
//! leftover session verification (`docs/REFLECT_PLAN.md` §10.4, §10.8).
//!
//! Shared by both `memoryd` (`siltbed-daemon`) and `silt reflect test` (`apps/silt`).

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

use siltbed_core::ids::EventId;
use siltbed_core::reflect::{ReflectEngineKind, ReflectTurn};
use tracing::warn;

use crate::engine::{ReflectCallControl, ReflectEngine};
use crate::error::ReflectError;
use crate::parse::parse_and_verify;
use crate::process::{check_program_executable, is_reflect_run_dir_name};
use crate::prompt::{build_prompt, reflect_output_schema};
use crate::types::ReflectParseOutcome;

/// Compile-time hardcoded sample user turn shared by `silt reflect test` and daemon dry-run probes.
pub const SAMPLE_TURN_TEXT: &str =
    "以后在这个仓库里，每次提交前都先跑 cargo fmt 和 cargo test，回复统一用简短中文。";

/// Compile-time hardcoded sample assistant opening reply.
pub const SAMPLE_ASSISTANT_REPLY: &str = "明白，之后会先运行格式化和测试，并用简短中文回复。";

/// Maximum directories visited during one post-call leftover session scan (§10.8).
pub const MAX_LEFTOVER_SCAN_DIRS: usize = 50_000;

/// Maximum newly created files scanned during one post-call leftover session scan (§10.8).
pub const MAX_LEFTOVER_SCAN_FILES: usize = 256;

/// Maximum directory nesting depth traversed beneath a vendor session directory (§10.8).
/// Agents keep deep tool output trees next to transcripts, so the directory count is the real bound.
pub const MAX_LEFTOVER_SCAN_DEPTH: usize = 64;

/// Hard wall-clock deadline for one post-call leftover session scan (§10.8).
pub const MAX_LEFTOVER_SCAN_DURATION: Duration = Duration::from_secs(10);

/// Maximum bytes streamed from any single new transcript file (§10.8).
const MAX_LEFTOVER_FILE_BYTES: u64 = 16 * 1024 * 1024;

/// Maximum total bytes streamed across all new transcript files in one check (§10.8).
const MAX_LEFTOVER_TOTAL_BYTES: u64 = 64 * 1024 * 1024;

/// Streaming read chunk size.
const LEFTOVER_STREAM_CHUNK_BYTES: usize = 16 * 1024;

/// Grace skew when comparing file mtime against invocation start time (covers coarse FS clocks).
const MTIME_SKEW_GRACE: Duration = Duration::from_secs(5);

/// Three-state outcome of post-call leftover session verification (`docs/REFLECT_PLAN.md` §10.8).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeftoverCheckOutcome {
    /// Scan completed within all bounds and confirmed no leftover session referenced this run.
    Clean,
    /// Found a vendor directory or transcript file referencing this invocation's `r-<16hex>` run.
    Found,
    /// Scan hit a directory, file, depth, byte, or wall-clock limit (or I/O error) before
    /// confirming cleanliness; callers pause with ordinary error `session_check_incomplete`.
    Incomplete,
}

/// Vendor home directories scoped strictly to what the caller provides (never defaults to real `~`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReflectVendorHomes {
    pub claude: Option<PathBuf>,
    pub codex: Option<PathBuf>,
}

impl ReflectVendorHomes {
    /// Return the configured vendor root directory for a local agent engine kind, if any.
    pub fn for_kind(&self, kind: ReflectEngineKind) -> Option<&Path> {
        match kind {
            ReflectEngineKind::ClaudeCode => self.claude.as_deref(),
            ReflectEngineKind::Codex => self.codex.as_deref(),
            ReflectEngineKind::OpenAiCompatible => None,
        }
    }
}

/// File identity fingerprint for detecting local agent program upgrades/replacements (§10.8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ProgramFingerprint {
    pub len: u64,
    pub mtime_secs: i64,
    pub mtime_nanos: u32,
    #[cfg(unix)]
    pub dev: u64,
    #[cfg(unix)]
    pub ino: u64,
}

/// Fingerprint an executable program file by size, modification time, and (on Unix) device+inode.
pub fn fingerprint_program(program: &Path) -> Result<ProgramFingerprint, ReflectError> {
    check_program_executable(program)?;
    let meta = fs::metadata(program).map_err(|_| ReflectError::ProgramMissing)?;
    let (mtime_secs, mtime_nanos) = match meta.modified() {
        Ok(t) => match t.duration_since(UNIX_EPOCH) {
            Ok(d) => (
                i64::try_from(d.as_secs()).unwrap_or(i64::MAX),
                d.subsec_nanos(),
            ),
            Err(e) => {
                let d = e.duration();
                (
                    -i64::try_from(d.as_secs()).unwrap_or(i64::MAX),
                    d.subsec_nanos(),
                )
            }
        },
        Err(_) => (0, 0),
    };
    Ok(ProgramFingerprint {
        len: meta.len(),
        mtime_secs,
        mtime_nanos,
        #[cfg(unix)]
        dev: meta.dev(),
        #[cfg(unix)]
        ino: meta.ino(),
    })
}

/// Construct the fixed sample turns used for both `silt reflect test` and daemon startup probes.
pub fn sample_turns() -> Vec<ReflectTurn> {
    vec![ReflectTurn {
        short_id: "U1".into(),
        event_id: EventId::from_raw("sample-event-1"),
        occurred_at: 0,
        is_new: true,
        user_text: SAMPLE_TURN_TEXT.to_owned(),
        assistant_preview: Some(SAMPLE_ASSISTANT_REPLY.to_owned()),
    }]
}

/// Execute the shared hardcoded sample dry-run against `engine` and verify its structured output
/// (§10.6, §10.8). Never reads any database or real conversation.
pub fn run_sample_probe(
    engine: &dyn ReflectEngine,
    deadline: Instant,
    cancel: &Arc<AtomicBool>,
) -> Result<ReflectParseOutcome, ReflectError> {
    let control = ReflectCallControl::new(Arc::clone(cancel));
    run_sample_probe_with_control(engine, deadline, &control)
}

/// Like [`run_sample_probe`], passing [`ReflectCallControl`] (cancel flag, optional separate
/// shutdown-only leftover scan cancel flag, and stopped-sending notifier, §10.8).
pub fn run_sample_probe_with_control(
    engine: &dyn ReflectEngine,
    deadline: Instant,
    control: &ReflectCallControl,
) -> Result<ReflectParseOutcome, ReflectError> {
    let turns = sample_turns();
    let prompt = build_prompt(&turns, &[]).map_err(|_| ReflectError::BadOutput)?;
    let schema = reflect_output_schema();
    let raw = engine.complete_with_control(&prompt, &schema, deadline, control)?;
    parse_and_verify(&raw, &turns, &[])
}

/// Scan ONLY inside `vendor_home` for any session directory or transcript file written during this
/// invocation referencing `target_run_dir`'s unique random name (`r-<16hex>`, §10.8).
///
/// - Streaming byte search: independent of JSON line length (never truncates long JSONL records).
/// - For Claude Code, any project directory whose name contains `r-<16hex>` is immediately `Found`.
/// - Strictly bounded by directory count, new-file count, depth, per-file/total bytes, and
///   wall-clock duration; skips all symlinks; never logs paths or content (fixed error codes only).
/// - Hitting any bound without finding a match returns [`LeftoverCheckOutcome::Incomplete`], never
///   falsely reporting [`LeftoverCheckOutcome::Clean`].
pub fn check_leftover_session_files(
    kind: ReflectEngineKind,
    vendor_home: &Path,
    target_run_dir: &Path,
    started_at: SystemTime,
) -> LeftoverCheckOutcome {
    let never_cancel = AtomicBool::new(false);
    check_leftover_session_files_cancellable(
        kind,
        vendor_home,
        target_run_dir,
        started_at,
        &never_cancel,
    )
}

/// Like [`check_leftover_session_files`], stopping promptly and returning
/// [`LeftoverCheckOutcome::Incomplete`] when `cancel` is set so daemon shutdown never stalls
/// behind a large directory scan (§10.8).
pub fn check_leftover_session_files_cancellable(
    kind: ReflectEngineKind,
    vendor_home: &Path,
    target_run_dir: &Path,
    started_at: SystemTime,
    cancel: &AtomicBool,
) -> LeftoverCheckOutcome {
    check_leftover_within(
        kind,
        vendor_home,
        target_run_dir,
        started_at,
        LeftoverScanLimits {
            dirs: MAX_LEFTOVER_SCAN_DIRS,
            files: MAX_LEFTOVER_SCAN_FILES,
            depth: MAX_LEFTOVER_SCAN_DEPTH,
            file_bytes: MAX_LEFTOVER_FILE_BYTES,
            total_bytes: MAX_LEFTOVER_TOTAL_BYTES,
            duration: MAX_LEFTOVER_SCAN_DURATION,
        },
        cancel,
    )
}

#[derive(Debug, Clone, Copy)]
struct LeftoverScanLimits {
    dirs: usize,
    files: usize,
    depth: usize,
    file_bytes: u64,
    total_bytes: u64,
    duration: Duration,
}

#[allow(clippy::too_many_lines)]
fn check_leftover_within(
    kind: ReflectEngineKind,
    vendor_home: &Path,
    target_run_dir: &Path,
    started_at: SystemTime,
    limits: LeftoverScanLimits,
    cancel: &AtomicBool,
) -> LeftoverCheckOutcome {
    let roots: Vec<PathBuf> = match kind {
        ReflectEngineKind::ClaudeCode => vec![vendor_home.join("projects")],
        ReflectEngineKind::Codex => vec![
            vendor_home.join("sessions"),
            vendor_home.join("archived_sessions"),
        ],
        ReflectEngineKind::OpenAiCompatible => return LeftoverCheckOutcome::Clean,
    };

    let Some(run_name) = target_run_dir
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| is_reflect_run_dir_name(n))
    else {
        warn!(
            code = "session_check_incomplete",
            "leftover session check missing valid run directory token"
        );
        return LeftoverCheckOutcome::Incomplete;
    };
    let needle = run_name.as_bytes();

    let deadline = Instant::now() + limits.duration;
    let min_mtime = started_at.checked_sub(MTIME_SKEW_GRACE);

    // Phase 1: Bounded newest-first walk over non-symlink directories, collecting `.jsonl` files
    // created during this invocation. Also detects Claude project directory names containing
    // `r-<16hex>` immediately.
    let mut dirs_visited = 0usize;
    let mut incomplete = false;
    let mut candidates: Vec<(Option<SystemTime>, PathBuf)> = Vec::new();
    let max_candidates = limits.files.saturating_mul(4).max(limits.files);

    let mut stack: Vec<(PathBuf, usize)> = roots.into_iter().map(|r| (r, 0)).collect();
    while let Some((dir, depth)) = stack.pop() {
        if cancel.load(Ordering::SeqCst) || Instant::now() >= deadline {
            incomplete = true;
            break;
        }
        let meta = match fs::symlink_metadata(&dir) {
            Ok(m) => m,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => {
                incomplete = true;
                continue;
            }
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
            continue;
        }
        if dirs_visited >= limits.dirs {
            incomplete = true;
            break;
        }
        dirs_visited += 1;

        let entries = match fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => {
                incomplete = true;
                continue;
            }
        };
        let mut subdirs: Vec<(Option<SystemTime>, PathBuf)> = Vec::new();
        for entry_res in entries {
            if cancel.load(Ordering::SeqCst) || Instant::now() >= deadline {
                incomplete = true;
                break;
            }
            let Ok(entry) = entry_res else {
                incomplete = true;
                continue;
            };
            let Ok(ft) = entry.file_type() else {
                incomplete = true;
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let path = entry.path();
            if ft.is_dir() {
                if kind == ReflectEngineKind::ClaudeCode
                    && entry
                        .file_name()
                        .as_encoded_bytes()
                        .windows(needle.len())
                        .any(|w| w == needle)
                {
                    warn!(
                        code = "session_left_behind",
                        "local reflection invocation left a project directory in vendor home"
                    );
                    return LeftoverCheckOutcome::Found;
                }
                if depth < limits.depth {
                    let mtime = entry.metadata().ok().and_then(|m| m.modified().ok());
                    subdirs.push((mtime, path));
                } else {
                    incomplete = true;
                }
            } else if ft.is_file() && is_jsonl_file(&path) {
                let meta = entry.metadata().ok();
                let mtime = meta.as_ref().and_then(|m| m.modified().ok());
                // A leftover session file was created by this invocation. Long-lived transcripts
                // the user is still appending to (often far larger than the byte limits) are not
                // candidates, so ordinary use never makes the check incomplete.
                let born = meta.as_ref().and_then(|m| m.created().ok()).or(mtime);
                if let (Some(min_t), Some(born)) = (min_mtime, born)
                    && born < min_t
                {
                    continue;
                }
                if candidates.len() >= max_candidates {
                    incomplete = true;
                    continue;
                }
                candidates.push((mtime, path));
            }
        }
        // Push oldest first so the newest directory is popped next and any directory limit drops
        // oldest directories first while still recording `incomplete` if unvisited remain.
        subdirs.sort_by_key(|d| d.0);
        stack.extend(subdirs.into_iter().map(|(_, path)| (path, depth + 1)));
    }

    // Prioritize most recently modified files so freshly leaked transcripts are caught first.
    candidates.sort_by_key(|a| std::cmp::Reverse(a.0));
    if candidates.len() > limits.files {
        incomplete = true;
    }

    // Phase 2: Stream up to `limits.files` new candidate files within byte and time limits.
    let mut total_bytes_left = limits.total_bytes;
    for (_, path) in candidates.into_iter().take(limits.files) {
        if cancel.load(Ordering::SeqCst) || Instant::now() >= deadline || total_bytes_left == 0 {
            incomplete = true;
            break;
        }
        let allowed_for_file = limits.file_bytes.min(total_bytes_left);
        match stream_file_contains_bytes(&path, needle, allowed_for_file, deadline, cancel) {
            StreamSearchResult::Found => {
                warn!(
                    code = "session_left_behind",
                    "local reflection invocation left a session file in vendor home"
                );
                return LeftoverCheckOutcome::Found;
            }
            StreamSearchResult::NotFound { bytes_read } => {
                total_bytes_left = total_bytes_left.saturating_sub(bytes_read);
            }
            StreamSearchResult::Incomplete { bytes_read } => {
                total_bytes_left = total_bytes_left.saturating_sub(bytes_read);
                incomplete = true;
            }
        }
    }

    if incomplete {
        if !cancel.load(Ordering::SeqCst) {
            warn!(
                code = "session_check_incomplete",
                "leftover session check did not finish within scan limits"
            );
        }
        LeftoverCheckOutcome::Incomplete
    } else {
        LeftoverCheckOutcome::Clean
    }
}

fn is_jsonl_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("jsonl"))
}

enum StreamSearchResult {
    Found,
    NotFound { bytes_read: u64 },
    Incomplete { bytes_read: u64 },
}

/// Stream a regular non-symlink file in fixed-size chunks searching for `needle` across chunk
/// boundaries without buffering full lines or parsing JSON (§10.8).
fn stream_file_contains_bytes(
    path: &Path,
    needle: &[u8],
    max_bytes: u64,
    deadline: Instant,
    cancel: &AtomicBool,
) -> StreamSearchResult {
    debug_assert_ne!(needle, b"");
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return StreamSearchResult::NotFound { bytes_read: 0 };
        }
        Err(_) => return StreamSearchResult::Incomplete { bytes_read: 0 },
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return StreamSearchResult::NotFound { bytes_read: 0 };
    }
    let mut file = match fs::File::open(path) {
        Ok(f) => f,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return StreamSearchResult::NotFound { bytes_read: 0 };
        }
        Err(_) => return StreamSearchResult::Incomplete { bytes_read: 0 },
    };

    let overlap = needle.len().saturating_sub(1);
    let mut buf = vec![0u8; overlap + LEFTOVER_STREAM_CHUNK_BYTES];
    let mut carry = 0usize;
    let mut total_read = 0u64;

    loop {
        if cancel.load(Ordering::SeqCst) || Instant::now() >= deadline {
            return StreamSearchResult::Incomplete {
                bytes_read: total_read,
            };
        }
        let remaining_budget = max_bytes.saturating_sub(total_read);
        if remaining_budget == 0 {
            // Check whether the file actually has more unread bytes past the cap.
            let mut probe = [0u8; 1];
            return match file.read(&mut probe) {
                Ok(0) => StreamSearchResult::NotFound {
                    bytes_read: total_read,
                },
                _ => StreamSearchResult::Incomplete {
                    bytes_read: total_read,
                },
            };
        }
        let to_read = usize::try_from(remaining_budget)
            .unwrap_or(LEFTOVER_STREAM_CHUNK_BYTES)
            .min(LEFTOVER_STREAM_CHUNK_BYTES);
        match file.read(&mut buf[carry..carry + to_read]) {
            Ok(0) => {
                return StreamSearchResult::NotFound {
                    bytes_read: total_read,
                };
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => {
                return StreamSearchResult::Incomplete {
                    bytes_read: total_read,
                };
            }
            Ok(n) => {
                total_read = total_read.saturating_add(n as u64);
                let window_end = carry + n;
                if window_end >= needle.len()
                    && buf[..window_end].windows(needle.len()).any(|w| w == needle)
                {
                    return StreamSearchResult::Found;
                }
                if overlap > 0 {
                    let keep = window_end.min(overlap);
                    buf.copy_within(window_end - keep..window_end, 0);
                    carry = keep;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leftover_check_matches_only_current_run_dir_and_skips_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let claude_home = tmp.path().join(".claude");
        let proj_dir = claude_home.join("projects").join("p1");
        fs::create_dir_all(&proj_dir).unwrap();

        let run_root = tmp.path().join("run").join("reflect");
        let cur_run = run_root.join("r-0123456789abcdef");
        let other_run = run_root.join("r-fedcba9876543210");
        fs::create_dir_all(cur_run.join("cwd")).unwrap();
        fs::create_dir_all(other_run.join("cwd")).unwrap();
        let started = SystemTime::now();

        // Unrelated invocation's session file must NOT trigger a false positive.
        fs::write(
            proj_dir.join("other.jsonl"),
            format!(
                "{{\"type\":\"user\",\"cwd\":\"{}\"}}\n",
                other_run.join("cwd").display()
            ),
        )
        .unwrap();
        assert_eq!(
            check_leftover_session_files(
                ReflectEngineKind::ClaudeCode,
                &claude_home,
                &cur_run,
                started,
            ),
            LeftoverCheckOutcome::Clean
        );

        // Symlinked file pointing to a matching file must be ignored.
        #[cfg(unix)]
        {
            let outside = tmp.path().join("outside.jsonl");
            fs::write(
                &outside,
                format!(
                    "{{\"type\":\"user\",\"cwd\":\"{}\"}}\n",
                    cur_run.join("cwd").display()
                ),
            )
            .unwrap();
            std::os::unix::fs::symlink(&outside, proj_dir.join("sym.jsonl")).unwrap();
            assert_eq!(
                check_leftover_session_files(
                    ReflectEngineKind::ClaudeCode,
                    &claude_home,
                    &cur_run,
                    started,
                ),
                LeftoverCheckOutcome::Clean
            );
        }

        // Real session file with `cwd` inside `cur_run` MUST be detected!
        fs::write(
            proj_dir.join("leaked.jsonl"),
            format!(
                "{{\"type\":\"user\",\"cwd\":\"{}\"}}\n",
                cur_run.join("cwd").display()
            ),
        )
        .unwrap();
        assert_eq!(
            check_leftover_session_files(
                ReflectEngineKind::ClaudeCode,
                &claude_home,
                &cur_run,
                started,
            ),
            LeftoverCheckOutcome::Found
        );
    }

    #[test]
    fn leftover_check_looks_at_newest_directories_first_when_over_the_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let claude_home = tmp.path().join(".claude");
        let projects = claude_home.join("projects");
        let cur_run = tmp.path().join("run").join("r-0123456789abcdef");
        let leaked = projects.join("p-030");
        fs::create_dir_all(&leaked).unwrap();
        fs::write(
            leaked.join("leaked.jsonl"),
            format!("{{\"cwd\":\"{}\"}}\n", cur_run.join("cwd").display()),
        )
        .unwrap();
        // Many old project directories sort both before and after the leaked one by name.
        let old = SystemTime::now() - Duration::from_hours(24);
        for n in (0..60).filter(|n| *n != 30) {
            let dir = projects.join(format!("p-{n:03}"));
            fs::create_dir(&dir).unwrap();
            fs::File::open(&dir).unwrap().set_modified(old).unwrap();
        }
        assert_eq!(
            check_leftover_within(
                ReflectEngineKind::ClaudeCode,
                &claude_home,
                &cur_run,
                SystemTime::now(),
                LeftoverScanLimits {
                    dirs: 2,
                    files: MAX_LEFTOVER_SCAN_FILES,
                    depth: MAX_LEFTOVER_SCAN_DEPTH,
                    file_bytes: MAX_LEFTOVER_FILE_BYTES,
                    total_bytes: MAX_LEFTOVER_TOTAL_BYTES,
                    duration: MAX_LEFTOVER_SCAN_DURATION,
                },
                &AtomicBool::new(false),
            ),
            LeftoverCheckOutcome::Found
        );

        // Without the leak, hitting max_dirs returns Incomplete (never Clean!).
        fs::remove_file(leaked.join("leaked.jsonl")).unwrap();
        assert_eq!(
            check_leftover_within(
                ReflectEngineKind::ClaudeCode,
                &claude_home,
                &cur_run,
                SystemTime::now(),
                LeftoverScanLimits {
                    dirs: 2,
                    files: MAX_LEFTOVER_SCAN_FILES,
                    depth: MAX_LEFTOVER_SCAN_DEPTH,
                    file_bytes: MAX_LEFTOVER_FILE_BYTES,
                    total_bytes: MAX_LEFTOVER_TOTAL_BYTES,
                    duration: MAX_LEFTOVER_SCAN_DURATION,
                },
                &AtomicBool::new(false),
            ),
            LeftoverCheckOutcome::Incomplete
        );
    }

    #[test]
    fn leftover_check_detects_codex_payload_cwd_only_for_current_run_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let codex_home = tmp.path().join(".codex");
        let sess_dir = codex_home
            .join("sessions")
            .join("2026")
            .join("12")
            .join("31");
        fs::create_dir_all(&sess_dir).unwrap();

        let cur_run = tmp
            .path()
            .join("run")
            .join("reflect")
            .join("r-0011223344556677");
        fs::create_dir_all(cur_run.join("cwd")).unwrap();
        let started = SystemTime::now();

        fs::write(
            sess_dir.join("rollout-test.jsonl"),
            format!(
                "{{\"type\":\"session_meta\",\"payload\":{{\"cwd\":\"{}\"}}}}\n",
                cur_run.join("cwd").display()
            ),
        )
        .unwrap();
        assert_eq!(
            check_leftover_session_files(ReflectEngineKind::Codex, &codex_home, &cur_run, started),
            LeftoverCheckOutcome::Found
        );
    }

    #[test]
    fn leftover_check_handles_overlong_lines_claude_dir_name_and_modified_file_cap_incomplete() {
        // 1. Streaming byte search finds `r-<16hex>` even in a >270 KiB single JSONL line
        //    (and across streaming chunk boundaries).
        let tmp = tempfile::tempdir().unwrap();
        let claude_home = tmp.path().join(".claude");
        let d = claude_home.join("projects/p");
        fs::create_dir_all(&d).unwrap();
        let run = tmp.path().join("r-1234567812345678");
        let start = SystemTime::now();
        let long_line = serde_json::json!({
            "type": "user",
            "message": {"role": "user", "content": "x".repeat(270_000)},
            "cwd": run.join("cwd")
        })
        .to_string();
        fs::write(d.join("one.jsonl"), &long_line).unwrap();
        assert_eq!(
            check_leftover_session_files(ReflectEngineKind::ClaudeCode, &claude_home, &run, start),
            LeftoverCheckOutcome::Found
        );

        // 2. Claude project directory whose name itself contains `r-<16hex>` is immediately Found,
        //    even without any `.jsonl` file inside it!
        fs::remove_file(d.join("one.jsonl")).unwrap();
        let leaked_proj_dir = claude_home
            .join("projects")
            .join("-private-tmp-run-reflect-r-1234567812345678-cwd");
        fs::create_dir_all(&leaked_proj_dir).unwrap();
        assert_eq!(
            check_leftover_session_files(ReflectEngineKind::ClaudeCode, &claude_home, &run, start),
            LeftoverCheckOutcome::Found
        );
        fs::remove_dir_all(&leaked_proj_dir).unwrap();

        // 3. More than MAX_LEFTOVER_SCAN_FILES (256) files created during this invocation where
        //    the leaked file is older than the 256 newest -> MUST return Incomplete, NEVER Clean!
        let codex_home = tmp.path().join(".codex");
        let sess = codex_home.join("sessions/2026/12/31");
        fs::create_dir_all(&sess).unwrap();
        let run2 = tmp.path().join("r-abcdef0123456789");
        let start2 = SystemTime::now();
        let target_file = sess.join("one.jsonl");
        fs::write(
            &target_file,
            serde_json::json!({"type":"session_meta","payload":{"cwd": run2.join("cwd")}})
                .to_string(),
        )
        .unwrap();
        // Force `one.jsonl` to be slightly older (within skew grace) than the 256 newer files.
        let slightly_older = start2 - Duration::from_secs(1);
        fs::File::open(&target_file)
            .unwrap()
            .set_modified(slightly_older)
            .unwrap();
        let newer = start2 + Duration::from_secs(1);
        for i in 0..256 {
            let p = sess.join(format!("unrelated-{i}.jsonl"));
            fs::write(&p, r#"{"type":"session_meta","payload":{"cwd":"/other"}}"#).unwrap();
            fs::File::open(&p).unwrap().set_modified(newer).unwrap();
        }
        assert_eq!(
            check_leftover_session_files(ReflectEngineKind::Codex, &codex_home, &run2, start2),
            LeftoverCheckOutcome::Incomplete
        );

        // 4. Old unmodified files (older than skew grace) do NOT count toward the 256 cap -> Clean!
        let codex_old = tmp.path().join(".codex-old");
        let sess_old = codex_old.join("sessions/2026/12/31");
        fs::create_dir_all(&sess_old).unwrap();
        let yesterday = start2 - Duration::from_hours(24);
        for i in 0..300 {
            let p = sess_old.join(format!("old-{i}.jsonl"));
            fs::write(&p, r#"{"type":"session_meta","payload":{"cwd":"/other"}}"#).unwrap();
            fs::File::open(&p).unwrap().set_modified(yesterday).unwrap();
        }
        assert_eq!(
            check_leftover_session_files(ReflectEngineKind::Codex, &codex_old, &run2, start2),
            LeftoverCheckOutcome::Clean
        );
    }

    #[test]
    fn leftover_check_stays_clean_beside_a_huge_active_transcript_and_deep_trees() {
        let tmp = tempfile::tempdir().unwrap();
        let claude_home = tmp.path().join(".claude");
        let project = claude_home.join("projects").join("busy");
        let deep = (0..20).fold(project.clone(), |dir, n| dir.join(format!("d{n}")));
        fs::create_dir_all(&deep).unwrap();
        let run = tmp.path().join("r-0f1e2d3c4b5a6978");

        // The user's own long-running session: created long ago, far over the per-file limit, and
        // still being appended to while the check runs.
        let active = project.join("active.jsonl");
        let file = fs::File::create(&active).unwrap();
        file.set_len(MAX_LEFTOVER_FILE_BYTES + 1).unwrap();
        file.set_modified(SystemTime::now() - Duration::from_hours(24))
            .unwrap();
        file.set_modified(SystemTime::now()).unwrap();
        let start = SystemTime::now();
        let check = || {
            check_leftover_session_files(ReflectEngineKind::ClaudeCode, &claude_home, &run, start)
        };
        // macOS moves the creation time back together with an earlier modification time.
        #[cfg(target_os = "macos")]
        assert_eq!(check(), LeftoverCheckOutcome::Clean);

        // A new file at the bottom of the same deep tree is still found.
        fs::write(deep.join("new.jsonl"), run.join("cwd").to_str().unwrap()).unwrap();
        assert_eq!(check(), LeftoverCheckOutcome::Found);
    }

    #[test]
    fn program_fingerprint_detects_size_and_replacement_changes() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let prog = tmp.path().join("fake-prog");
        fs::write(&prog, "#!/bin/sh\necho 1\n").unwrap();
        fs::set_permissions(&prog, fs::Permissions::from_mode(0o700)).unwrap();
        let fp1 = fingerprint_program(&prog).unwrap();

        // Replace with different content / new inode via atomic rename.
        let prog_new = tmp.path().join("fake-prog.new");
        fs::write(&prog_new, "#!/bin/sh\necho updated\n").unwrap();
        fs::set_permissions(&prog_new, fs::Permissions::from_mode(0o700)).unwrap();
        fs::rename(&prog_new, &prog).unwrap();
        let fp2 = fingerprint_program(&prog).unwrap();

        assert_ne!(fp1, fp2);
    }

    #[test]
    fn leftover_check_handles_three_thousand_old_dirs_and_finds_real_leak() {
        let tmp = tempfile::tempdir().unwrap();
        let claude_home = tmp.path().join(".claude");
        let projects = claude_home.join("projects");
        fs::create_dir_all(&projects).unwrap();
        let run = tmp.path().join("r-1234567890abcdef");
        for n in 0..3_000 {
            fs::create_dir(projects.join(format!("old-{n:04}"))).unwrap();
        }
        let start = SystemTime::now();

        // 3,000 empty old directories must scan cleanly without hitting the directory cap.
        assert_eq!(
            check_leftover_session_files(ReflectEngineKind::ClaudeCode, &claude_home, &run, start),
            LeftoverCheckOutcome::Clean
        );

        // One real leaked transcript hidden inside one of the 3,000 directories MUST still be found.
        fs::write(
            projects.join("old-1500").join("leaked.jsonl"),
            format!("{{\"cwd\":\"{}\"}}\n", run.join("cwd").display()),
        )
        .unwrap();
        assert_eq!(
            check_leftover_session_files(ReflectEngineKind::ClaudeCode, &claude_home, &run, start),
            LeftoverCheckOutcome::Found
        );

        // Setting `cancel` stops the scan immediately without traversing the 3,000 directories.
        let cancelled = AtomicBool::new(true);
        let t0 = Instant::now();
        assert_eq!(
            check_leftover_session_files_cancellable(
                ReflectEngineKind::ClaudeCode,
                &claude_home,
                &run,
                start,
                &cancelled,
            ),
            LeftoverCheckOutcome::Incomplete
        );
        assert!(
            t0.elapsed() < Duration::from_millis(200),
            "cancelled leftover scan must stop immediately"
        );
    }
}
