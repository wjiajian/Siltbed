//! Verified storage, download (with resumable `.part` files), and local import for built-in
//! embedding models under `<models_dir>/<model_name>/`.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};

use siltbed_core::hash::Sha256Stream;
use thiserror::Error;

use crate::catalog::{BuiltinModel, ModelFile};

const MODELSCOPE_BASE: &str = "https://modelscope.cn/models";
const MODEL_LOCK_FILE: &str = ".lock";
const USER_AGENT: &str = "silt";
const IO_BUF_LEN: usize = 64 * 1024;
const MAX_REDIRECTS: usize = 10;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const SEND_TIMEOUT: Duration = Duration::from_secs(15);
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);
/// `ureq` limits the whole body, not a pause in it, so a large file takes several requests.
const BODY_TIMEOUT: Duration = Duration::from_secs(60);

/// Fast on-disk status for a built-in model based on file presence and exact byte sizes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileState {
    Missing,
    Incomplete,
    Ready,
}

/// Progress snapshot emitted while downloading or importing model files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    pub file: &'static str,
    pub file_done: u64,
    pub file_total: u64,
    pub total_done: u64,
    pub total_bytes: u64,
}

/// Errors returned by model verification, download, or local import.
#[derive(Debug, Error)]
pub enum FilesError {
    #[error("required model file is missing: {file}")]
    Missing { file: &'static str },
    #[error("model file size mismatch for {file}: expected {expected} bytes, got {actual}")]
    SizeMismatch {
        file: &'static str,
        expected: u64,
        actual: u64,
    },
    #[error("model file SHA-256 mismatch for {file}")]
    HashMismatch { file: &'static str },
    #[error("model file {file} exceeded expected size of {expected} bytes")]
    SizeExceeded { file: &'static str, expected: u64 },
    #[error("unsafe model path: {reason}")]
    UnsafePath { reason: &'static str },
    #[error("HTTP download failed for {file}: {reason}")]
    Http {
        file: &'static str,
        status: Option<u16>,
        reason: &'static str,
    },
    #[error("refused non-HTTPS redirect while downloading {file}")]
    InsecureRedirect { file: &'static str },
    #[error("another command is already downloading or importing this model")]
    Busy,
    #[error("model download or import was cancelled")]
    Cancelled,
    #[error("filesystem error ({reason}): {source}")]
    Io {
        reason: &'static str,
        #[source]
        source: io::Error,
    },
}

impl FilesError {
    /// Stable machine-readable error code.
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Missing { .. } => "file_missing",
            Self::SizeMismatch { .. } => "size_mismatch",
            Self::HashMismatch { .. } => "hash_mismatch",
            Self::SizeExceeded { .. } => "size_exceeded",
            Self::UnsafePath { .. } => "unsafe_path",
            Self::Http { .. } => "http_error",
            Self::InsecureRedirect { .. } => "insecure_redirect",
            Self::Busy => "model_busy",
            Self::Cancelled => "cancelled",
            Self::Io { .. } => "io_error",
        }
    }
}

/// Inspect `<models_dir>/<model.name>/` by file presence and byte size only.
pub fn state(models_dir: &Path, model: &BuiltinModel) -> FileState {
    match check_dir_metadata(models_dir) {
        DirCheck::Missing => return FileState::Missing,
        DirCheck::Invalid => return FileState::Incomplete,
        DirCheck::Ready => {}
    }

    let target_dir = models_dir.join(model.name);
    match check_dir_metadata(&target_dir) {
        DirCheck::Missing => return FileState::Missing,
        DirCheck::Invalid => return FileState::Incomplete,
        DirCheck::Ready => {}
    }

    let mut ready_count = 0usize;
    let mut any_present = false;

    for file in model.files {
        let path = target_dir.join(file.name);
        match fs::symlink_metadata(&path) {
            Ok(meta) => {
                any_present = true;
                if meta.file_type().is_file() && meta.len() == file.size {
                    ready_count += 1;
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(_) => {
                any_present = true;
            }
        }

        let part = part_path(&target_dir, file.name);
        match fs::symlink_metadata(&part) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Ok(_) | Err(_) => {
                any_present = true;
            }
        }
    }

    if ready_count == model.files.len() {
        FileState::Ready
    } else if !any_present {
        FileState::Missing
    } else {
        FileState::Incomplete
    }
}

/// Verify that every file of `model` exists, is a regular non-symlink file, and matches both its
/// pinned byte size and full SHA-256 digest.
pub fn verify(models_dir: &Path, model: &BuiltinModel) -> Result<(), FilesError> {
    verify_existing_dir(models_dir)?;
    let target_dir = models_dir.join(model.name);
    verify_existing_dir(&target_dir)?;

    for file in model.files {
        let path = target_dir.join(file.name);
        verify_single_file(&path, file)?;
    }
    Ok(())
}

/// Count completed file bytes plus in-progress `.part` bytes for `model` (§17.1).
///
/// Each file contributes at most its pinned `file.size`, and completed regular files are counted
/// without double-counting any leftover `.part` file. Symlinks and non-regular files are ignored.
pub fn downloaded_bytes(models_dir: &Path, model: &BuiltinModel) -> u64 {
    if !matches!(check_dir_metadata(models_dir), DirCheck::Ready) {
        return 0;
    }
    let target_dir = models_dir.join(model.name);
    if !matches!(check_dir_metadata(&target_dir), DirCheck::Ready) {
        return 0;
    }

    let mut total = 0u64;
    for file in model.files {
        let dest = target_dir.join(file.name);
        if let Ok(meta) = fs::symlink_metadata(&dest)
            && meta.file_type().is_file()
            && meta.len() == file.size
        {
            total = total.saturating_add(file.size);
            continue;
        }
        let part = part_path(&target_dir, file.name);
        if let Ok(meta) = fs::symlink_metadata(&part)
            && meta.file_type().is_file()
        {
            total = total.saturating_add(meta.len().min(file.size));
        }
    }
    total.min(model.total_bytes())
}

/// Download all files for `model` from `ModelScope` into `<models_dir>/<model.name>/` with
/// resumable `.part` staging and full SHA-256 verification.
pub fn download(
    models_dir: &Path,
    model: &BuiltinModel,
    progress: &mut dyn FnMut(Progress),
) -> Result<(), FilesError> {
    download_from_base_cancellable(models_dir, model, MODELSCOPE_BASE, false, &mut |p| {
        progress(p);
        ControlFlow::Continue(())
    })
}

/// Same as [`download`], stopping cleanly and preserving `.part` files when `progress` returns
/// [`ControlFlow::Break`].
pub fn download_cancellable(
    models_dir: &Path,
    model: &BuiltinModel,
    progress: &mut dyn FnMut(Progress) -> ControlFlow<()>,
) -> Result<(), FilesError> {
    download_from_base_cancellable(models_dir, model, MODELSCOPE_BASE, false, progress)
}

/// Import all files for `model` from a local directory `from` into `<models_dir>/<model.name>/`,
/// verifying exact size and SHA-256 before moving each file into place.
pub fn import(
    models_dir: &Path,
    model: &BuiltinModel,
    from: &Path,
    progress: &mut dyn FnMut(Progress),
) -> Result<(), FilesError> {
    import_cancellable(models_dir, model, from, &mut |p| {
        progress(p);
        ControlFlow::Continue(())
    })
}

/// Same as [`import`], stopping cleanly when `progress` returns [`ControlFlow::Break`].
pub fn import_cancellable(
    models_dir: &Path,
    model: &BuiltinModel,
    from: &Path,
    progress: &mut dyn FnMut(Progress) -> ControlFlow<()>,
) -> Result<(), FilesError> {
    verify_existing_dir(from)?;
    let target_dir = ensure_model_dir(models_dir, model)?;
    let _lock = acquire_model_lock(&target_dir)?;
    let total_bytes = model.total_bytes();
    let mut completed_before = 0u64;

    for file in model.files {
        let dest = target_dir.join(file.name);
        if dest_already_verified(&dest, file)? {
            let _ = remove_regular_if_exists(&part_path(&target_dir, file.name));
            completed_before += file.size;
            if progress(Progress {
                file: file.name,
                file_done: file.size,
                file_total: file.size,
                total_done: completed_before,
                total_bytes,
            })
            .is_break()
            {
                return Err(FilesError::Cancelled);
            }
            continue;
        }

        import_one_file(
            &from.join(file.name),
            &target_dir,
            &dest,
            file,
            completed_before,
            total_bytes,
            progress,
        )?;
        completed_before += file.size;
    }

    Ok(())
}

fn import_one_file(
    src_path: &Path,
    target_dir: &Path,
    dest: &Path,
    file: &ModelFile,
    completed_before: u64,
    total_bytes: u64,
    progress: &mut dyn FnMut(Progress) -> ControlFlow<()>,
) -> Result<(), FilesError> {
    let mut src = open_regular_read(src_path, file.name)?;
    let src_meta = src.metadata().map_err(|source| FilesError::Io {
        reason: "stat_import_source",
        source,
    })?;
    if src_meta.len() > file.size {
        return Err(FilesError::SizeExceeded {
            file: file.name,
            expected: file.size,
        });
    }
    if src_meta.len() != file.size {
        return Err(FilesError::SizeMismatch {
            file: file.name,
            expected: file.size,
            actual: src_meta.len(),
        });
    }

    let part = part_path(target_dir, file.name);
    let mut out = create_fresh_part(&part)?;
    let mut hasher = Sha256Stream::default();
    let mut buf = vec![0u8; IO_BUF_LEN];
    let mut written = 0u64;

    loop {
        let n = match src.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(source) => {
                drop(out);
                let _ = remove_regular_if_exists(&part);
                return Err(FilesError::Io {
                    reason: "read_import_source",
                    source,
                });
            }
        };
        let chunk = buf.get(..n).ok_or(FilesError::Io {
            reason: "read_buffer_bounds",
            source: io::Error::other("short read slice"),
        })?;
        written = written.saturating_add(n as u64);
        if written > file.size {
            drop(out);
            let _ = remove_regular_if_exists(&part);
            return Err(FilesError::SizeExceeded {
                file: file.name,
                expected: file.size,
            });
        }
        if let Err(source) = out.write_all(chunk) {
            drop(out);
            let _ = remove_regular_if_exists(&part);
            return Err(FilesError::Io {
                reason: "write_part_file",
                source,
            });
        }
        hasher.update(chunk);
        if progress(Progress {
            file: file.name,
            file_done: written,
            file_total: file.size,
            total_done: completed_before + written,
            total_bytes,
        })
        .is_break()
        {
            drop(out);
            let _ = remove_regular_if_exists(&part);
            return Err(FilesError::Cancelled);
        }
    }

    if written != file.size {
        drop(out);
        let _ = remove_regular_if_exists(&part);
        return Err(FilesError::SizeMismatch {
            file: file.name,
            expected: file.size,
            actual: written,
        });
    }

    if hasher.finish_hex() != file.sha256 {
        drop(out);
        let _ = remove_regular_if_exists(&part);
        return Err(FilesError::HashMismatch { file: file.name });
    }

    commit_part_file(out, &part, dest, target_dir)
}

#[cfg(test)]
pub(crate) fn download_from_base(
    models_dir: &Path,
    model: &BuiltinModel,
    base_url: &str,
    allow_http: bool,
    progress: &mut dyn FnMut(Progress),
) -> Result<(), FilesError> {
    download_from_base_cancellable(models_dir, model, base_url, allow_http, &mut |p| {
        progress(p);
        ControlFlow::Continue(())
    })
}

pub(crate) fn download_from_base_cancellable(
    models_dir: &Path,
    model: &BuiltinModel,
    base_url: &str,
    allow_http: bool,
    progress: &mut dyn FnMut(Progress) -> ControlFlow<()>,
) -> Result<(), FilesError> {
    let target_dir = ensure_model_dir(models_dir, model)?;
    let _lock = acquire_model_lock(&target_dir)?;
    let total_bytes = model.total_bytes();
    let mut completed_before = 0u64;

    let agent = build_http_agent(allow_http);

    for file in model.files {
        let dest = target_dir.join(file.name);
        let part = part_path(&target_dir, file.name);

        if dest_already_verified(&dest, file)? {
            let _ = remove_regular_if_exists(&part);
            completed_before += file.size;
            if progress(Progress {
                file: file.name,
                file_done: file.size,
                file_total: file.size,
                total_done: completed_before,
                total_bytes,
            })
            .is_break()
            {
                return Err(FilesError::Cancelled);
            }
            continue;
        }
        // Remove any corrupted or wrong-sized destination before re-downloading.
        remove_regular_if_exists(&dest)?;

        let url = model.download_url_with_base(base_url, file);
        let mut had = inspect_existing_part(&part, file)?;
        loop {
            let result = download_one_file(
                &agent,
                &url,
                allow_http,
                &target_dir,
                &part,
                &dest,
                file,
                completed_before,
                total_bytes,
                progress,
            );
            let Err(error) = result else { break };
            // Go on from where the connection ended, as long as every request gets further.
            let has = inspect_existing_part(&part, file)?;
            if !is_interrupted(&error) || has <= had {
                return Err(error);
            }
            had = has;
        }
        completed_before += file.size;
    }

    Ok(())
}

fn is_interrupted(error: &FilesError) -> bool {
    matches!(
        error,
        FilesError::SizeMismatch { .. }
            | FilesError::Io {
                reason: "read_http_body",
                ..
            }
    )
}

#[allow(clippy::too_many_arguments)]
fn download_one_file(
    agent: &ureq::Agent,
    url: &str,
    allow_http: bool,
    target_dir: &Path,
    part: &Path,
    dest: &Path,
    file: &ModelFile,
    completed_before: u64,
    total_bytes: u64,
    progress: &mut dyn FnMut(Progress) -> ControlFlow<()>,
) -> Result<(), FilesError> {
    let mut resume_from = inspect_existing_part(part, file)?;
    if resume_from == file.size {
        if verify_path_hash(part, file.size, file.sha256)? {
            let handle = open_regular_read(part, file.name)?;
            commit_part_file(handle, part, dest, target_dir)?;
            if progress(Progress {
                file: file.name,
                file_done: file.size,
                file_total: file.size,
                total_done: completed_before + file.size,
                total_bytes,
            })
            .is_break()
            {
                return Err(FilesError::Cancelled);
            }
            return Ok(());
        }
        remove_regular_if_exists(part)?;
        resume_from = 0;
    }

    // Retry once without `Range` if the server rejects our range offset (HTTP 416).
    let mut response = fetch_with_redirects(agent, url, resume_from, allow_http, file.name)?;
    if resume_from > 0 && response.status().as_u16() == 416 {
        remove_regular_if_exists(part)?;
        resume_from = 0;
        response = fetch_with_redirects(agent, url, 0, allow_http, file.name)?;
    }

    let (mut out, written, hasher) = prepare_download_sink(&response, resume_from, part, file)?;
    if progress(Progress {
        file: file.name,
        file_done: written,
        file_total: file.size,
        total_done: completed_before + written,
        total_bytes,
    })
    .is_break()
    {
        let _ = out.flush();
        let _ = out.sync_data();
        return Err(FilesError::Cancelled);
    }

    stream_response_to_part(
        response,
        out,
        written,
        hasher,
        target_dir,
        part,
        dest,
        file,
        completed_before,
        total_bytes,
        progress,
    )
}

fn prepare_download_sink(
    response: &ureq::http::Response<ureq::Body>,
    resume_from: u64,
    part: &Path,
    file: &ModelFile,
) -> Result<(File, u64, Sha256Stream), FilesError> {
    let status = response.status().as_u16();
    let (out, written, hasher) = match (resume_from, status) {
        (offset, 206) if offset > 0 => {
            if let Some(cr_value) = response
                .headers()
                .get("content-range")
                .and_then(|v| v.to_str().ok())
            {
                match parse_content_range(cr_value, offset) {
                    ParsedContentRange::KnownTotal(total) if total > file.size => {
                        remove_regular_if_exists(part)?;
                        return Err(FilesError::SizeExceeded {
                            file: file.name,
                            expected: file.size,
                        });
                    }
                    ParsedContentRange::KnownTotal(_) | ParsedContentRange::UnknownTotal => {}
                    ParsedContentRange::Invalid => {
                        remove_regular_if_exists(part)?;
                        return Err(FilesError::Http {
                            file: file.name,
                            status: Some(status),
                            reason: "invalid_content_range",
                        });
                    }
                }
            }
            let (out, hasher) = open_part_for_resume(part, offset, file.name)?;
            (out, offset, hasher)
        }
        (_, 200) => (create_fresh_part(part)?, 0u64, Sha256Stream::default()),
        _ => {
            return Err(FilesError::Http {
                file: file.name,
                status: Some(status),
                reason: "unexpected_status",
            });
        }
    };

    if let Some(cl) = response
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        && written.saturating_add(cl) > file.size
    {
        drop(out);
        remove_regular_if_exists(part)?;
        return Err(FilesError::SizeExceeded {
            file: file.name,
            expected: file.size,
        });
    }

    Ok((out, written, hasher))
}

#[allow(clippy::too_many_arguments)]
fn stream_response_to_part(
    response: ureq::http::Response<ureq::Body>,
    mut out: File,
    mut written: u64,
    mut hasher: Sha256Stream,
    target_dir: &Path,
    part: &Path,
    dest: &Path,
    file: &ModelFile,
    completed_before: u64,
    total_bytes: u64,
    progress: &mut dyn FnMut(Progress) -> ControlFlow<()>,
) -> Result<(), FilesError> {
    let mut reader = response.into_body().into_reader();
    let mut buf = vec![0u8; IO_BUF_LEN];

    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(source) => {
                // Keep `.part` intact on transient network failure so the next run can resume.
                let _ = out.flush();
                let _ = out.sync_data();
                return Err(FilesError::Io {
                    reason: "read_http_body",
                    source,
                });
            }
        };

        let chunk = buf.get(..n).ok_or(FilesError::Io {
            reason: "read_buffer_bounds",
            source: io::Error::other("short read slice"),
        })?;
        let next_written = written.saturating_add(n as u64);
        if next_written > file.size {
            drop(out);
            remove_regular_if_exists(part)?;
            return Err(FilesError::SizeExceeded {
                file: file.name,
                expected: file.size,
            });
        }

        out.write_all(chunk).map_err(|source| FilesError::Io {
            reason: "write_part_file",
            source,
        })?;
        hasher.update(chunk);
        written = next_written;

        if progress(Progress {
            file: file.name,
            file_done: written,
            file_total: file.size,
            total_done: completed_before + written,
            total_bytes,
        })
        .is_break()
        {
            // Keep `.part` intact on cancellation so the next run can resume (§17.1).
            let _ = out.flush();
            let _ = out.sync_data();
            return Err(FilesError::Cancelled);
        }
    }

    out.flush().map_err(|source| FilesError::Io {
        reason: "flush_part_file",
        source,
    })?;

    if written != file.size {
        // Preserve partial bytes for resume on truncated responses.
        let _ = out.sync_data();
        return Err(FilesError::SizeMismatch {
            file: file.name,
            expected: file.size,
            actual: written,
        });
    }

    if hasher.finish_hex() != file.sha256 {
        drop(out);
        remove_regular_if_exists(part)?;
        return Err(FilesError::HashMismatch { file: file.name });
    }

    commit_part_file(out, part, dest, target_dir)
}

fn build_http_agent(allow_http: bool) -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .user_agent(USER_AGENT)
        .https_only(!allow_http)
        .timeout_connect(Some(CONNECT_TIMEOUT))
        .timeout_send_request(Some(SEND_TIMEOUT))
        .timeout_recv_response(Some(RESPONSE_TIMEOUT))
        .timeout_recv_body(Some(BODY_TIMEOUT))
        .no_delay(true)
        .build();
    config.into()
}

fn fetch_with_redirects(
    agent: &ureq::Agent,
    initial_url: &str,
    resume_from: u64,
    allow_http: bool,
    file: &'static str,
) -> Result<ureq::http::Response<ureq::Body>, FilesError> {
    if !allow_http && !is_https_url(initial_url) {
        return Err(FilesError::InsecureRedirect { file });
    }

    let mut current_url = initial_url.to_owned();
    for _ in 0..=MAX_REDIRECTS {
        let mut req = agent.get(&current_url);
        if resume_from > 0 {
            req = req.header("Range", format!("bytes={resume_from}-"));
        }
        let resp = req.call().map_err(|err| FilesError::Http {
            file,
            status: None,
            reason: classify_ureq_error(&err),
        })?;

        let status = resp.status().as_u16();
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            let Some(location) = resp.headers().get("location").and_then(|v| v.to_str().ok())
            else {
                return Err(FilesError::Http {
                    file,
                    status: Some(status),
                    reason: "missing_redirect_location",
                });
            };
            current_url = resolve_redirect_url(&current_url, location, allow_http, file)?;
            continue;
        }
        return Ok(resp);
    }

    Err(FilesError::Http {
        file,
        status: None,
        reason: "too_many_redirects",
    })
}

fn classify_ureq_error(err: &ureq::Error) -> &'static str {
    match err {
        ureq::Error::Timeout(_) => "timeout",
        ureq::Error::HostNotFound => "host_not_found",
        ureq::Error::ConnectionFailed => "connection_failed",
        ureq::Error::Tls(_) => "tls_error",
        ureq::Error::Io(_) => "transport_io",
        _ => "request_failed",
    }
}

fn is_https_url(url: &str) -> bool {
    url.get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
}

fn is_http_url(url: &str) -> bool {
    url.get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
}

pub(crate) fn resolve_redirect_url(
    current: &str,
    location: &str,
    allow_http: bool,
    file: &'static str,
) -> Result<String, FilesError> {
    let loc = location.trim();
    if loc.is_empty() {
        return Err(FilesError::InsecureRedirect { file });
    }

    let current_is_https = is_https_url(current);
    let target = if is_https_url(loc) {
        loc.to_owned()
    } else if is_http_url(loc) {
        if !allow_http || current_is_https {
            return Err(FilesError::InsecureRedirect { file });
        }
        loc.to_owned()
    } else if let Some(rest) = loc.strip_prefix("//") {
        let scheme = if current_is_https || !allow_http {
            "https"
        } else {
            "http"
        };
        format!("{scheme}://{rest}")
    } else if loc.contains("://") {
        return Err(FilesError::InsecureRedirect { file });
    } else {
        let origin = url_origin(current).ok_or(FilesError::InsecureRedirect { file })?;
        if loc.starts_with('/') {
            format!("{origin}{loc}")
        } else {
            let base_dir = current
                .rfind('/')
                .and_then(|idx| current.get(..=idx))
                .unwrap_or(origin);
            format!("{base_dir}{loc}")
        }
    };

    if !is_https_url(&target) && (!allow_http || current_is_https || !is_http_url(&target)) {
        return Err(FilesError::InsecureRedirect { file });
    }
    Ok(target)
}

fn url_origin(url: &str) -> Option<&str> {
    let scheme_end = url.find("://")?;
    let after_scheme = scheme_end + 3;
    let host_part = url.get(after_scheme..)?;
    match host_part.find('/') {
        Some(rel) => url.get(..after_scheme + rel),
        None => Some(url),
    }
}

enum ParsedContentRange {
    KnownTotal(u64),
    UnknownTotal,
    Invalid,
}

fn parse_content_range(header: &str, expected_start: u64) -> ParsedContentRange {
    let Some(rest) = header.trim().strip_prefix("bytes ") else {
        return ParsedContentRange::Invalid;
    };
    let Some((range_part, total_part)) = rest.split_once('/') else {
        return ParsedContentRange::Invalid;
    };
    let Some((start_s, end_s)) = range_part.split_once('-') else {
        return ParsedContentRange::Invalid;
    };
    let (Ok(start), Ok(end)) = (start_s.trim().parse::<u64>(), end_s.trim().parse::<u64>()) else {
        return ParsedContentRange::Invalid;
    };
    if start != expected_start || end < start {
        return ParsedContentRange::Invalid;
    }
    let total_s = total_part.trim();
    if total_s == "*" {
        return ParsedContentRange::UnknownTotal;
    }
    match total_s.parse::<u64>() {
        Ok(total) if total > end => ParsedContentRange::KnownTotal(total),
        _ => ParsedContentRange::Invalid,
    }
}

fn part_path(target_dir: &Path, name: &str) -> PathBuf {
    target_dir.join(format!("{name}.part"))
}

fn inspect_existing_part(part: &Path, file: &ModelFile) -> Result<u64, FilesError> {
    match fs::symlink_metadata(part) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return Err(FilesError::UnsafePath {
                    reason: "part_path_not_regular_file",
                });
            }
            if meta.len() > file.size {
                remove_regular_if_exists(part)?;
                return Ok(0);
            }
            Ok(meta.len())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(0),
        Err(source) => Err(FilesError::Io {
            reason: "stat_part_file",
            source,
        }),
    }
}

fn open_part_for_resume(
    part: &Path,
    expected_offset: u64,
    file_name: &'static str,
) -> Result<(File, Sha256Stream), FilesError> {
    let mut opts = OpenOptions::new();
    opts.read(true).write(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NOFOLLOW);

    let mut file = opts
        .open(part)
        .map_err(|err| map_open_error(err, file_name, "open_part_for_resume"))?;
    let meta = file.metadata().map_err(|source| FilesError::Io {
        reason: "stat_part_file",
        source,
    })?;
    if !meta.file_type().is_file() {
        return Err(FilesError::UnsafePath {
            reason: "part_path_not_regular_file",
        });
    }
    #[cfg(unix)]
    file.set_permissions(fs::Permissions::from_mode(0o600))
        .map_err(|source| FilesError::Io {
            reason: "chmod_part_file",
            source,
        })?;
    if meta.len() != expected_offset {
        return Err(FilesError::SizeMismatch {
            file: file_name,
            expected: expected_offset,
            actual: meta.len(),
        });
    }

    let mut hasher = Sha256Stream::default();
    let mut buf = vec![0u8; IO_BUF_LEN];
    let mut remaining = expected_offset;
    while remaining > 0 {
        let to_read = usize::try_from(remaining)
            .unwrap_or(IO_BUF_LEN)
            .min(IO_BUF_LEN);
        let slice = buf.get_mut(..to_read).ok_or(FilesError::Io {
            reason: "hash_buffer_bounds",
            source: io::Error::other("short hash slice"),
        })?;
        let n = file.read(slice).map_err(|source| FilesError::Io {
            reason: "read_part_for_resume_hash",
            source,
        })?;
        if n == 0 {
            return Err(FilesError::SizeMismatch {
                file: file_name,
                expected: expected_offset,
                actual: expected_offset - remaining,
            });
        }
        if let Some(read_bytes) = slice.get(..n) {
            hasher.update(read_bytes);
        }
        remaining = remaining.saturating_sub(n as u64);
    }

    file.seek(SeekFrom::Start(expected_offset))
        .map_err(|source| FilesError::Io {
            reason: "seek_part_file",
            source,
        })?;
    Ok((file, hasher))
}

fn create_fresh_part(part: &Path) -> Result<File, FilesError> {
    remove_regular_if_exists(part)?;
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);

    let file = opts.open(part).map_err(|err| {
        if is_symlink_error(&err) {
            FilesError::UnsafePath {
                reason: "symlink_not_allowed",
            }
        } else {
            FilesError::Io {
                reason: "create_part_file",
                source: err,
            }
        }
    })?;
    #[cfg(unix)]
    file.set_permissions(fs::Permissions::from_mode(0o600))
        .map_err(|source| FilesError::Io {
            reason: "chmod_part_file",
            source,
        })?;
    Ok(file)
}

fn commit_part_file(
    file: File,
    part: &Path,
    dest: &Path,
    target_dir: &Path,
) -> Result<(), FilesError> {
    #[cfg(unix)]
    file.set_permissions(fs::Permissions::from_mode(0o600))
        .map_err(|source| FilesError::Io {
            reason: "chmod_part_file",
            source,
        })?;
    file.sync_all().map_err(|source| FilesError::Io {
        reason: "sync_part_file",
        source,
    })?;
    drop(file);

    // Refuse overwriting a symlink or directory at `dest`.
    match fs::symlink_metadata(dest) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.file_type().is_file() => {
            return Err(FilesError::UnsafePath {
                reason: "dest_not_regular_file",
            });
        }
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(source) => {
            return Err(FilesError::Io {
                reason: "stat_dest_file",
                source,
            });
        }
    }

    fs::rename(part, dest).map_err(|source| FilesError::Io {
        reason: "rename_part_to_dest",
        source,
    })?;
    fsync_dir(target_dir)?;
    Ok(())
}

fn dest_already_verified(dest: &Path, file: &ModelFile) -> Result<bool, FilesError> {
    match fs::symlink_metadata(dest) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return Err(FilesError::UnsafePath {
                    reason: "dest_not_regular_file",
                });
            }
            if meta.len() != file.size {
                return Ok(false);
            }
            verify_path_hash(dest, file.size, file.sha256)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(source) => Err(FilesError::Io {
            reason: "stat_dest_file",
            source,
        }),
    }
}

fn verify_single_file(path: &Path, file: &ModelFile) -> Result<(), FilesError> {
    let mut handle = open_regular_read(path, file.name)?;
    let meta = handle.metadata().map_err(|source| FilesError::Io {
        reason: "stat_model_file",
        source,
    })?;
    if meta.len() != file.size {
        return Err(FilesError::SizeMismatch {
            file: file.name,
            expected: file.size,
            actual: meta.len(),
        });
    }

    let mut hasher = Sha256Stream::default();
    let mut buf = vec![0u8; IO_BUF_LEN];
    let mut total = 0u64;
    loop {
        let n = handle.read(&mut buf).map_err(|source| FilesError::Io {
            reason: "read_model_file",
            source,
        })?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if total > file.size {
            return Err(FilesError::SizeMismatch {
                file: file.name,
                expected: file.size,
                actual: total,
            });
        }
        if let Some(chunk) = buf.get(..n) {
            hasher.update(chunk);
        }
    }

    if total != file.size {
        return Err(FilesError::SizeMismatch {
            file: file.name,
            expected: file.size,
            actual: total,
        });
    }
    if hasher.finish_hex() != file.sha256 {
        return Err(FilesError::HashMismatch { file: file.name });
    }
    Ok(())
}

fn verify_path_hash(
    path: &Path,
    expected_size: u64,
    expected_sha256: &str,
) -> Result<bool, FilesError> {
    let mut handle = open_regular_read(path, "")?;
    let mut hasher = Sha256Stream::default();
    let mut buf = vec![0u8; IO_BUF_LEN];
    let mut total = 0u64;
    loop {
        let n = handle.read(&mut buf).map_err(|source| FilesError::Io {
            reason: "hash_file",
            source,
        })?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if total > expected_size {
            return Ok(false);
        }
        if let Some(chunk) = buf.get(..n) {
            hasher.update(chunk);
        }
    }
    Ok(total == expected_size && hasher.finish_hex() == expected_sha256)
}

pub(crate) fn open_regular_read(path: &Path, file: &'static str) -> Result<File, FilesError> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NOFOLLOW);

    let handle = opts
        .open(path)
        .map_err(|err| map_open_error(err, file, "open_regular_file"))?;
    let meta = handle.metadata().map_err(|source| FilesError::Io {
        reason: "stat_opened_file",
        source,
    })?;
    if !meta.file_type().is_file() {
        return Err(FilesError::UnsafePath {
            reason: "expected_regular_file",
        });
    }
    Ok(handle)
}

fn map_open_error(err: io::Error, file: &'static str, reason: &'static str) -> FilesError {
    if is_symlink_error(&err) {
        FilesError::UnsafePath {
            reason: "symlink_not_allowed",
        }
    } else if err.kind() == io::ErrorKind::NotFound {
        FilesError::Missing { file }
    } else {
        FilesError::Io {
            reason,
            source: err,
        }
    }
}

fn is_symlink_error(err: &io::Error) -> bool {
    #[cfg(unix)]
    {
        err.raw_os_error() == Some(libc::ELOOP)
    }
    #[cfg(not(unix))]
    {
        let _ = err;
        false
    }
}

fn remove_regular_if_exists(path: &Path) -> Result<(), FilesError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return Err(FilesError::UnsafePath {
                    reason: "refused_remove_non_regular_file",
                });
            }
            match fs::remove_file(path) {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(source) => Err(FilesError::Io {
                    reason: "remove_file",
                    source,
                }),
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(FilesError::Io {
            reason: "stat_before_remove",
            source,
        }),
    }
}

enum DirCheck {
    Missing,
    Invalid,
    Ready,
}

fn check_dir_metadata(dir: &Path) -> DirCheck {
    match fs::symlink_metadata(dir) {
        Ok(meta) if meta.file_type().is_dir() && !meta.file_type().is_symlink() => DirCheck::Ready,
        Err(err) if err.kind() == io::ErrorKind::NotFound => DirCheck::Missing,
        Ok(_) | Err(_) => DirCheck::Invalid,
    }
}

fn verify_existing_dir(dir: &Path) -> Result<(), FilesError> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(FilesError::UnsafePath {
                    reason: "expected_directory",
                });
            }
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Err(FilesError::Missing { file: "" }),
        Err(source) => Err(FilesError::Io {
            reason: "stat_directory",
            source,
        }),
    }
}

fn ensure_model_dir(models_dir: &Path, model: &BuiltinModel) -> Result<PathBuf, FilesError> {
    ensure_private_dir(models_dir)?;
    let target_dir = models_dir.join(model.name);
    ensure_private_dir(&target_dir)?;
    Ok(target_dir)
}

/// Hold an exclusive non-blocking OS lock on `<model_dir>/.lock` for the duration of a download or
/// import. The lock file is intentionally kept on disk so releasing and unlinking never race.
fn acquire_model_lock(target_dir: &Path) -> Result<File, FilesError> {
    let lock_path = target_dir.join(MODEL_LOCK_FILE);
    let mut opts = OpenOptions::new();
    opts.create(true).read(true).write(true).truncate(false);
    #[cfg(unix)]
    opts.mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);

    let file = opts.open(&lock_path).map_err(|err| {
        if is_symlink_error(&err) {
            FilesError::UnsafePath {
                reason: "symlink_not_allowed",
            }
        } else {
            FilesError::Io {
                reason: "open_lock_file",
                source: err,
            }
        }
    })?;
    let meta = file.metadata().map_err(|source| FilesError::Io {
        reason: "stat_lock_file",
        source,
    })?;
    if !meta.file_type().is_file() {
        return Err(FilesError::UnsafePath {
            reason: "lock_path_not_regular_file",
        });
    }
    match file.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => return Err(FilesError::Busy),
        Err(fs::TryLockError::Error(source)) => {
            return Err(FilesError::Io {
                reason: "lock_model_dir",
                source,
            });
        }
    }
    #[cfg(unix)]
    file.set_permissions(fs::Permissions::from_mode(0o600))
        .map_err(|source| FilesError::Io {
            reason: "chmod_lock_file",
            source,
        })?;
    Ok(file)
}

fn ensure_private_dir(dir: &Path) -> Result<(), FilesError> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(FilesError::UnsafePath {
                    reason: "expected_directory",
                });
            }
            #[cfg(unix)]
            {
                let mode = meta.mode() & 0o777;
                if (mode & 0o077) != 0 {
                    fs::set_permissions(dir, fs::Permissions::from_mode(mode & !0o077)).map_err(
                        |source| FilesError::Io {
                            reason: "tighten_dir_permissions",
                            source,
                        },
                    )?;
                }
            }
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            if let Some(parent) = dir.parent()
                && !parent.as_os_str().is_empty()
            {
                ensure_parent_chain_exists(parent)?;
            }
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            builder.mode(0o700);
            builder.create(dir).map_err(|source| FilesError::Io {
                reason: "create_private_dir",
                source,
            })?;
            #[cfg(unix)]
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(|source| {
                FilesError::Io {
                    reason: "chmod_private_dir",
                    source,
                }
            })?;
            Ok(())
        }
        Err(source) => Err(FilesError::Io {
            reason: "stat_private_dir",
            source,
        }),
    }
}

fn ensure_parent_chain_exists(dir: &Path) -> Result<(), FilesError> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                let target_meta = fs::metadata(dir).map_err(|source| FilesError::Io {
                    reason: "stat_parent_dir",
                    source,
                })?;
                if !target_meta.is_dir() {
                    return Err(FilesError::UnsafePath {
                        reason: "parent_not_directory",
                    });
                }
                return Ok(());
            }
            if !meta.is_dir() {
                return Err(FilesError::UnsafePath {
                    reason: "parent_not_directory",
                });
            }
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            if let Some(parent) = dir.parent()
                && !parent.as_os_str().is_empty()
            {
                ensure_parent_chain_exists(parent)?;
            }
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            builder.mode(0o700);
            builder.create(dir).map_err(|source| FilesError::Io {
                reason: "create_parent_dir",
                source,
            })?;
            #[cfg(unix)]
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(|source| {
                FilesError::Io {
                    reason: "chmod_parent_dir",
                    source,
                }
            })?;
            Ok(())
        }
        Err(source) => Err(FilesError::Io {
            reason: "stat_parent_dir",
            source,
        }),
    }
}

fn fsync_dir(dir: &Path) -> Result<(), FilesError> {
    #[cfg(unix)]
    {
        let mut opts = OpenOptions::new();
        opts.read(true).custom_flags(libc::O_NOFOLLOW);
        let handle = opts.open(dir).map_err(|source| FilesError::Io {
            reason: "open_dir_for_sync",
            source,
        })?;
        handle.sync_all().map_err(|source| FilesError::Io {
            reason: "sync_dir",
            source,
        })?;
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };
    use std::thread;

    use siltbed_core::embedding::Pooling;
    use siltbed_core::hash::sha256_hex;

    use crate::catalog::{ModelArchitecture, ModelDType};

    const FILE_A_DATA: &[u8] = b"{\"hidden_size\":32}\n";
    const FILE_B_DATA: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";

    fn test_model() -> BuiltinModel {
        let sha_a: &'static str = Box::leak(sha256_hex(FILE_A_DATA).into_boxed_str());
        let sha_b: &'static str = Box::leak(sha256_hex(FILE_B_DATA).into_boxed_str());
        let files: &'static [ModelFile] = Box::leak(
            vec![
                ModelFile {
                    name: "config.json",
                    size: FILE_A_DATA.len() as u64,
                    sha256: sha_a,
                },
                ModelFile {
                    name: "weights.bin",
                    size: FILE_B_DATA.len() as u64,
                    sha256: sha_b,
                },
            ]
            .into_boxed_slice(),
        );
        BuiltinModel {
            name: "test-model",
            repo: "org/test-model",
            revision: "rev1",
            architecture: ModelArchitecture::Bert,
            dtype: ModelDType::F32,
            dimensions: 32,
            max_tokens: 128,
            query_prefix: "query: ",
            document_prefix: "passage: ",
            pooling: Pooling::Mean,
            similarity_threshold: Some(0.5),
            files,
        }
    }

    #[derive(Clone)]
    struct RecordedRequest {
        path: String,
        user_agent: Option<String>,
        range: Option<String>,
    }

    #[derive(Clone, Copy)]
    enum ServerMode {
        Standard,
        IgnoreRange,
        CorruptWeights,
        OversizedContentLength,
        OversizedStream,
        RedirectWeights,
        /// Ends every connection after this many bytes of the body.
        Interrupted(usize),
    }

    impl ServerMode {
        fn body_limit(self) -> usize {
            match self {
                Self::Interrupted(limit) => limit,
                _ => usize::MAX,
            }
        }
    }

    struct MockServer {
        base_url: String,
        requests: Arc<Mutex<Vec<RecordedRequest>>>,
        bytes_sent: Arc<AtomicUsize>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl MockServer {
        fn start(mode: ServerMode, expected_requests: usize) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let bytes_sent = Arc::new(AtomicUsize::new(0));
            let req_clone = Arc::clone(&requests);
            let sent_clone = Arc::clone(&bytes_sent);

            let handle = thread::spawn(move || {
                for _ in 0..expected_requests {
                    let Ok((stream, _)) = listener.accept() else {
                        break;
                    };
                    handle_mock_connection(stream, mode, &req_clone, &sent_clone);
                }
            });

            Self {
                base_url: format!("http://{addr}/models"),
                requests,
                bytes_sent,
                handle: Some(handle),
            }
        }

        fn join(mut self) {
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    fn handle_mock_connection(
        mut stream: std::net::TcpStream,
        mode: ServerMode,
        requests: &Mutex<Vec<RecordedRequest>>,
        bytes_sent: &AtomicUsize,
    ) {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut request_line = String::new();
        if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
            return;
        }
        let path = request_line
            .split_whitespace()
            .nth(1)
            .unwrap_or("/")
            .to_owned();
        let mut user_agent = None;
        let mut range = None;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                break;
            }
            if let Some((k, v)) = line.split_once(':') {
                if k.eq_ignore_ascii_case("user-agent") {
                    user_agent = Some(v.trim().to_owned());
                } else if k.eq_ignore_ascii_case("range") {
                    range = Some(v.trim().to_owned());
                }
            }
        }
        requests.lock().unwrap().push(RecordedRequest {
            path: path.clone(),
            user_agent,
            range: range.clone(),
        });

        if matches!(mode, ServerMode::RedirectWeights)
            && path.ends_with("/weights.bin")
            && !path.starts_with("/cdn/")
        {
            let resp = "HTTP/1.1 302 Found\r\nLocation: /cdn/weights.bin\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(resp.as_bytes());
            return;
        }

        let body: Vec<u8> = if path.ends_with("/config.json") {
            FILE_A_DATA.to_vec()
        } else if path.ends_with("/weights.bin") {
            match mode {
                ServerMode::CorruptWeights => {
                    let mut b = FILE_B_DATA.to_vec();
                    b[0] ^= 0xff;
                    b
                }
                ServerMode::OversizedContentLength => vec![b'Z'; FILE_B_DATA.len() + 10],
                ServerMode::OversizedStream => {
                    let hdr = "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n";
                    let _ = stream.write_all(hdr.as_bytes());
                    let chunk = vec![b'X'; 4096];
                    // Send up to 16 MiB so a broken pipe proves the client aborted well before EOF.
                    for _ in 0..4096 {
                        if stream.write_all(&chunk).is_err() {
                            break;
                        }
                        bytes_sent.fetch_add(chunk.len(), Ordering::Relaxed);
                    }
                    return;
                }
                _ => FILE_B_DATA.to_vec(),
            }
        } else {
            let resp = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(resp.as_bytes());
            return;
        };

        if let Some(r) = range.as_deref()
            && !matches!(mode, ServerMode::IgnoreRange)
            && let Some(start) = r
                .strip_prefix("bytes=")
                .and_then(|s| s.strip_suffix('-'))
                .and_then(|s| s.parse::<usize>().ok())
            && start < body.len()
        {
            let slice = &body[start..];
            let end = body.len() - 1;
            let hdr = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len(),
                slice.len()
            );
            let _ = stream.write_all(hdr.as_bytes());
            let _ = stream.write_all(&slice[..slice.len().min(mode.body_limit())]);
            bytes_sent.fetch_add(slice.len(), Ordering::Relaxed);
            return;
        }

        let hdr = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(hdr.as_bytes());
        let _ = stream.write_all(&body[..body.len().min(mode.body_limit())]);
        bytes_sent.fetch_add(body.len(), Ordering::Relaxed);
    }

    #[test]
    fn download_fresh_checks_user_agent_permissions_and_idempotency() {
        let tmp = tempfile::tempdir().unwrap();
        let models_dir = tmp.path().join("models");
        let model = test_model();
        assert_eq!(state(&models_dir, &model), FileState::Missing);

        let server = MockServer::start(ServerMode::Standard, 2);
        let mut updates = Vec::new();
        download_from_base(&models_dir, &model, &server.base_url, true, &mut |p| {
            updates.push(p);
        })
        .unwrap();

        let reqs = server.requests.lock().unwrap().clone();
        server.join();

        assert_eq!(reqs.len(), 2);
        assert!(reqs.iter().all(|r| r.user_agent.as_deref() == Some("silt")));
        assert!(reqs.iter().all(|r| r.range.is_none()));
        assert_eq!(state(&models_dir, &model), FileState::Ready);
        verify(&models_dir, &model).unwrap();
        assert_eq!(updates.last().unwrap().total_done, model.total_bytes());

        #[cfg(unix)]
        {
            let dir_mode = fs::symlink_metadata(models_dir.join(model.name))
                .unwrap()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700);
            let file_mode = fs::symlink_metadata(models_dir.join(model.name).join("weights.bin"))
                .unwrap()
                .mode()
                & 0o777;
            assert_eq!(file_mode, 0o600);
        }

        // Second run must skip verified files without touching the network.
        let server2 = MockServer::start(ServerMode::Standard, 0);
        download_from_base(&models_dir, &model, &server2.base_url, true, &mut |_| {}).unwrap();
        assert!(server2.requests.lock().unwrap().is_empty());
        server2.join();
    }

    #[test]
    fn download_resumes_from_part_with_range_header() {
        let tmp = tempfile::tempdir().unwrap();
        let models_dir = tmp.path().join("models");
        let model = test_model();
        let target_dir = models_dir.join(model.name);
        fs::create_dir_all(&target_dir).unwrap();
        fs::write(target_dir.join("config.json"), FILE_A_DATA).unwrap();
        fs::write(target_dir.join("weights.bin.part"), &FILE_B_DATA[..20]).unwrap();
        assert_eq!(state(&models_dir, &model), FileState::Incomplete);

        let server = MockServer::start(ServerMode::Standard, 1);
        download_from_base(&models_dir, &model, &server.base_url, true, &mut |_| {}).unwrap();
        let reqs = server.requests.lock().unwrap().clone();
        server.join();

        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].range.as_deref(), Some("bytes=20-"));
        assert!(!target_dir.join("weights.bin.part").exists());
        assert_eq!(state(&models_dir, &model), FileState::Ready);
        verify(&models_dir, &model).unwrap();
    }

    #[test]
    fn download_goes_on_after_interruptions_until_there_is_no_progress() {
        let tmp = tempfile::tempdir().unwrap();
        let model = test_model();
        let models_dir = tmp.path().join("models");
        // One request for config.json (19 bytes), then 62 bytes in parts of 20.
        let server = MockServer::start(ServerMode::Interrupted(20), 5);
        download_from_base(&models_dir, &model, &server.base_url, true, &mut |_| {}).unwrap();
        let ranges: Vec<_> = server
            .requests
            .lock()
            .unwrap()
            .iter()
            .map(|r| r.range.clone())
            .collect();
        server.join();
        assert_eq!(
            ranges[1..],
            [
                None,
                Some("bytes=20-".to_owned()),
                Some("bytes=40-".to_owned()),
                Some("bytes=60-".to_owned())
            ]
        );
        verify(&models_dir, &model).unwrap();

        let models_dir = tmp.path().join("stuck");
        let server = MockServer::start(ServerMode::Interrupted(0), 1);
        download_from_base(&models_dir, &model, &server.base_url, true, &mut |_| {}).unwrap_err();
        server.join();
    }

    #[test]
    fn download_rewrites_from_scratch_when_server_ignores_range() {
        let tmp = tempfile::tempdir().unwrap();
        let models_dir = tmp.path().join("models");
        let model = test_model();
        let target_dir = models_dir.join(model.name);
        fs::create_dir_all(&target_dir).unwrap();
        fs::write(target_dir.join("config.json"), FILE_A_DATA).unwrap();
        fs::write(target_dir.join("weights.bin.part"), b"stale-prefix").unwrap();

        let server = MockServer::start(ServerMode::IgnoreRange, 1);
        download_from_base(&models_dir, &model, &server.base_url, true, &mut |_| {}).unwrap();
        let reqs = server.requests.lock().unwrap().clone();
        server.join();

        assert_eq!(reqs[0].range.as_deref(), Some("bytes=12-"));
        verify(&models_dir, &model).unwrap();
    }

    #[test]
    fn download_rejects_hash_mismatch_and_deletes_part() {
        let tmp = tempfile::tempdir().unwrap();
        let models_dir = tmp.path().join("models");
        let model = test_model();
        let server = MockServer::start(ServerMode::CorruptWeights, 2);

        let err = download_from_base(&models_dir, &model, &server.base_url, true, &mut |_| {})
            .unwrap_err();
        server.join();

        assert!(matches!(
            err,
            FilesError::HashMismatch {
                file: "weights.bin"
            }
        ));
        let target_dir = models_dir.join(model.name);
        assert!(!target_dir.join("weights.bin").exists());
        assert!(!target_dir.join("weights.bin.part").exists());
    }

    #[test]
    fn download_aborts_immediately_when_size_exceeded() {
        for mode in [
            ServerMode::OversizedContentLength,
            ServerMode::OversizedStream,
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let models_dir = tmp.path().join("models");
            let model = test_model();
            let server = MockServer::start(mode, 2);

            let mut max_reported_done = 0u64;
            let err = download_from_base(&models_dir, &model, &server.base_url, true, &mut |p| {
                if p.file == "weights.bin" {
                    max_reported_done = max_reported_done.max(p.file_done);
                }
            })
            .unwrap_err();
            let sent = server.bytes_sent.load(Ordering::Relaxed);
            server.join();

            assert!(matches!(
                err,
                FilesError::SizeExceeded {
                    file: "weights.bin",
                    ..
                }
            ));
            assert!(max_reported_done <= FILE_B_DATA.len() as u64);
            assert!(
                sent < 8 * 1024 * 1024,
                "client should stop early rather than draining stream, sent {sent}"
            );
            let target_dir = models_dir.join(model.name);
            assert!(!target_dir.join("weights.bin").exists());
            assert!(!target_dir.join("weights.bin.part").exists());
        }
    }

    #[test]
    fn redirects_enforce_https_and_preserve_headers() {
        // HTTPS production mode refuses HTTP initial URLs and HTTPS -> HTTP downgrades.
        assert!(matches!(
            resolve_redirect_url("https://a.example/x", "http://b.example/y", false, "f"),
            Err(FilesError::InsecureRedirect { file: "f" })
        ));
        assert!(matches!(
            resolve_redirect_url("https://a.example/x", "http://b.example/y", true, "f"),
            Err(FilesError::InsecureRedirect { file: "f" })
        ));
        assert!(matches!(
            resolve_redirect_url("https://a.example/x", "file:///etc/passwd", false, "f"),
            Err(FilesError::InsecureRedirect { file: "f" })
        ));
        assert_eq!(
            resolve_redirect_url("https://a.example/dir/x", "/cdn/y", false, "f").unwrap(),
            "https://a.example/cdn/y"
        );
        assert_eq!(
            resolve_redirect_url(
                "https://a.example/dir/x",
                "https://cdn.example/y",
                false,
                "f"
            )
            .unwrap(),
            "https://cdn.example/y"
        );

        let tmp = tempfile::tempdir().unwrap();
        let models_dir = tmp.path().join("models");
        let model = test_model();
        let server = MockServer::start(ServerMode::RedirectWeights, 3);
        download_from_base(&models_dir, &model, &server.base_url, true, &mut |_| {}).unwrap();
        let reqs = server.requests.lock().unwrap().clone();
        server.join();
        assert_eq!(reqs.len(), 3);
        assert_eq!(reqs[2].path, "/cdn/weights.bin");
        assert_eq!(reqs[2].user_agent.as_deref(), Some("silt"));
        verify(&models_dir, &model).unwrap();
    }

    #[test]
    fn import_verifies_files_and_rejects_symlinks_and_corruption() {
        let tmp = tempfile::tempdir().unwrap();
        let src_dir = tmp.path().join("src");
        let models_dir = tmp.path().join("models");
        let model = test_model();
        fs::create_dir_all(&src_dir).unwrap();
        fs::write(src_dir.join("config.json"), FILE_A_DATA).unwrap();
        fs::write(src_dir.join("weights.bin"), FILE_B_DATA).unwrap();

        import(&models_dir, &model, &src_dir, &mut |_| {}).unwrap();
        assert_eq!(state(&models_dir, &model), FileState::Ready);
        verify(&models_dir, &model).unwrap();

        // Corrupt source fails hash check.
        let bad_models = tmp.path().join("bad_models");
        let mut corrupt = FILE_B_DATA.to_vec();
        corrupt[0] ^= 0x01;
        fs::write(src_dir.join("weights.bin"), &corrupt).unwrap();
        let err = import(&bad_models, &model, &src_dir, &mut |_| {}).unwrap_err();
        assert!(matches!(
            err,
            FilesError::HashMismatch {
                file: "weights.bin"
            }
        ));

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let sym_models = tmp.path().join("sym_models");
            let sym_src = tmp.path().join("sym_src");
            fs::create_dir_all(&sym_src).unwrap();
            fs::write(sym_src.join("config.json"), FILE_A_DATA).unwrap();
            let real_w = tmp.path().join("real_w.bin");
            fs::write(&real_w, FILE_B_DATA).unwrap();
            symlink(&real_w, sym_src.join("weights.bin")).unwrap();

            let err = import(&sym_models, &model, &sym_src, &mut |_| {}).unwrap_err();
            assert!(matches!(err, FilesError::UnsafePath { .. }));
        }
    }

    #[test]
    fn concurrent_download_or_import_is_rejected_without_touching_files() {
        let tmp = tempfile::tempdir().unwrap();
        let models_dir = tmp.path().join("models");
        let src_dir = tmp.path().join("src");
        let model = test_model();
        let target_dir = models_dir.join(model.name);
        fs::create_dir_all(&target_dir).unwrap();
        fs::create_dir_all(&src_dir).unwrap();
        fs::write(src_dir.join("config.json"), FILE_A_DATA).unwrap();
        fs::write(src_dir.join("weights.bin"), FILE_B_DATA).unwrap();

        // Hold an exclusive lock on the model lock file as another process would.
        let lock_path = target_dir.join(".lock");
        let lock_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        lock_file.try_lock().unwrap();

        let part_path = target_dir.join("weights.bin.part");
        fs::write(&part_path, b"keep-existing-part").unwrap();

        let server = MockServer::start(ServerMode::Standard, 0);
        let dl_res = download_from_base(&models_dir, &model, &server.base_url, true, &mut |_| {});
        assert!(
            matches!(dl_res, Err(FilesError::Busy)),
            "download must fail with Busy while lock is held, got {dl_res:?}"
        );
        assert!(server.requests.lock().unwrap().is_empty());
        server.join();

        let imp_res = import(&models_dir, &model, &src_dir, &mut |_| {});
        assert!(
            matches!(imp_res, Err(FilesError::Busy)),
            "import must fail with Busy while lock is held, got {imp_res:?}"
        );
        assert_eq!(fs::read(&part_path).unwrap(), b"keep-existing-part");
        assert!(!target_dir.join("config.json").exists());

        // Releasing the lock lets import succeed; the lock file stays behind with mode 0600.
        drop(lock_file);
        import(&models_dir, &model, &src_dir, &mut |_| {}).unwrap();
        verify(&models_dir, &model).unwrap();
        assert!(lock_path.is_file(), "lock file must be kept after finish");
        #[cfg(unix)]
        assert_eq!(
            fs::symlink_metadata(&lock_path).unwrap().mode() & 0o777,
            0o600
        );

        // A symlink at the lock path must be rejected without following it.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let sym_models = tmp.path().join("sym_lock_models");
            let sym_target = sym_models.join(model.name);
            fs::create_dir_all(&sym_target).unwrap();
            let outside = tmp.path().join("outside-lock");
            fs::write(&outside, b"keep").unwrap();
            symlink(&outside, sym_target.join(MODEL_LOCK_FILE)).unwrap();

            let err = import(&sym_models, &model, &src_dir, &mut |_| {}).unwrap_err();
            assert!(matches!(
                err,
                FilesError::UnsafePath {
                    reason: "symlink_not_allowed"
                }
            ));
            assert_eq!(fs::read(&outside).unwrap(), b"keep");
        }
    }

    #[test]
    fn downloaded_bytes_counts_completed_and_clamped_part_files() {
        let tmp = tempfile::tempdir().unwrap();
        let models_dir = tmp.path().join("models");
        let model = test_model();
        assert_eq!(downloaded_bytes(&models_dir, &model), 0);

        let target_dir = models_dir.join(model.name);
        fs::create_dir_all(&target_dir).unwrap();
        assert_eq!(downloaded_bytes(&models_dir, &model), 0);

        // Partial `.part` for config.json + oversized `.part` for weights.bin (must clamp).
        fs::write(target_dir.join("config.json.part"), &FILE_A_DATA[..5]).unwrap();
        fs::write(
            target_dir.join("weights.bin.part"),
            vec![0u8; FILE_B_DATA.len() + 100],
        )
        .unwrap();
        assert_eq!(
            downloaded_bytes(&models_dir, &model),
            5 + FILE_B_DATA.len() as u64
        );

        // Completed file must not double-count a leftover `.part`.
        fs::write(target_dir.join("config.json"), FILE_A_DATA).unwrap();
        assert_eq!(
            downloaded_bytes(&models_dir, &model),
            FILE_A_DATA.len() as u64 + FILE_B_DATA.len() as u64
        );

        // Wrong-sized dest falls back to `.part` length.
        fs::write(target_dir.join("weights.bin"), b"short").unwrap();
        fs::write(target_dir.join("weights.bin.part"), &FILE_B_DATA[..12]).unwrap();
        assert_eq!(
            downloaded_bytes(&models_dir, &model),
            FILE_A_DATA.len() as u64 + 12
        );
    }

    #[test]
    fn download_cancellable_preserves_part_and_allows_resume() {
        let tmp = tempfile::tempdir().unwrap();
        let models_dir = tmp.path().join("models");
        let model = test_model();

        // Cancel on first chunk of weights.bin after config.json completes.
        let server1 = MockServer::start(ServerMode::Interrupted(20), 2);
        let mut saw_weights = false;
        let err = download_from_base_cancellable(
            &models_dir,
            &model,
            &server1.base_url,
            true,
            &mut |p| {
                if p.file == "weights.bin" && p.file_done > 0 {
                    saw_weights = true;
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            },
        )
        .unwrap_err();
        server1.join();

        assert!(saw_weights);
        assert!(matches!(err, FilesError::Cancelled));
        let target_dir = models_dir.join(model.name);
        assert!(target_dir.join("config.json").is_file());
        let part_len = fs::metadata(target_dir.join("weights.bin.part"))
            .unwrap()
            .len();
        assert_eq!(part_len, 20);
        assert_eq!(
            downloaded_bytes(&models_dir, &model),
            FILE_A_DATA.len() as u64 + 20
        );

        // Subsequent download resumes from byte 20 via Range header and completes cleanly.
        let server2 = MockServer::start(ServerMode::Standard, 1);
        download_from_base(&models_dir, &model, &server2.base_url, true, &mut |_| {}).unwrap();
        let reqs = server2.requests.lock().unwrap().clone();
        server2.join();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].range.as_deref(), Some("bytes=20-"));
        assert_eq!(state(&models_dir, &model), FileState::Ready);
        verify(&models_dir, &model).unwrap();
    }
}
