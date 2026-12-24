//! Walking the vendors' directories and safely opening transcript files. Symbolic links beneath a
//! vendor root are never followed, nor reported.

use std::fs::{File, Metadata};
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use crate::{AdapterError, DiscoveredSource, Discovery};

pub(crate) const UUID_LEN: usize = 36;

/// Returns `true` if `text` is a hyphenated 36-byte ASCII UUID (`8-4-4-4-12`).
pub(crate) fn is_uuid(text: &str) -> bool {
    text.len() == UUID_LEN
        && text.bytes().enumerate().all(|(at, b)| match at {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

/// A directory or a regular file.
pub(crate) struct Entry {
    pub path: PathBuf,
    pub name: String,
    pub is_dir: bool,
}

/// What `dir` contains, in no particular order. What cannot be read, or has a name that is not
/// UTF-8, is added to `skipped`. A directory that does not exist is empty.
pub(crate) fn entries(dir: &Path, skipped: &mut usize) -> Vec<Entry> {
    if !is_real_dir(dir, skipped) {
        return Vec::new();
    }
    let Ok(found) = std::fs::read_dir(dir) else {
        *skipped += 1;
        return Vec::new();
    };
    let mut entries = Vec::new();
    for entry in found {
        // Unlike `Path::metadata`, the file type of an entry is that of a link itself.
        let Some((entry, kind)) = entry.ok().and_then(|e| e.file_type().ok().map(|k| (e, k)))
        else {
            *skipped += 1;
            continue;
        };
        if !kind.is_dir() && !kind.is_file() {
            continue;
        }
        let Ok(name) = entry.file_name().into_string() else {
            *skipped += 1;
            continue;
        };
        entries.push(Entry {
            path: entry.path(),
            name,
            is_dir: kind.is_dir(),
        });
    }
    entries
}

/// The directory `names` leads to from `base`, if none of them, `base` included, is missing or a
/// link.
pub(crate) fn subdir(base: &Path, names: &[&str], skipped: &mut usize) -> Option<PathBuf> {
    let mut dir = base.to_path_buf();
    for name in names {
        if !is_real_dir(&dir, skipped) {
            return None;
        }
        dir.push(name);
    }
    is_real_dir(&dir, skipped).then_some(dir)
}

fn is_real_dir(dir: &Path, skipped: &mut usize) -> bool {
    match std::fs::symlink_metadata(dir) {
        Ok(meta) => meta.is_dir(),
        Err(err) => {
            *skipped += usize::from(err.kind() != ErrorKind::NotFound);
            false
        }
    }
}

pub(crate) fn is_regular_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file())
}

/// Open `path` only if it lies strictly beneath `root`, neither `root` nor any component down to
/// `path` is a symbolic link, and the opened handle matches the checked inode. Ancestors above
/// `root` (such as `/tmp` -> `/private/tmp` on macOS) are allowed to be symlinks.
pub(crate) fn open_regular_file(root: &Path, path: &Path) -> Result<File, AdapterError> {
    let rel = path
        .strip_prefix(root)
        .map_err(|_| AdapterError::NotAFile)?;
    verify_path_components(root, rel)?;
    let file = File::open(path)?;
    verify_opened(&file, root, rel)?;
    Ok(file)
}

/// Check every component again, and that they still lead to the open file: a directory or the file
/// may have been swapped for a link right after the first check.
fn verify_opened(file: &File, root: &Path, rel: &Path) -> Result<(), AdapterError> {
    let path_meta = verify_path_components(root, rel)?;
    if same_file(&file.metadata()?, &path_meta) {
        Ok(())
    } else {
        Err(AdapterError::NotAFile)
    }
}

fn verify_path_components(root: &Path, rel: &Path) -> Result<Metadata, AdapterError> {
    let mut components = rel.components().peekable();
    if components.peek().is_none() {
        return Err(AdapterError::NotAFile);
    }
    if !std::fs::symlink_metadata(root)?.is_dir() {
        return Err(AdapterError::NotAFile);
    }
    let mut current = root.to_path_buf();
    while let Some(component) = components.next() {
        let Component::Normal(part) = component else {
            return Err(AdapterError::NotAFile);
        };
        current.push(part);
        let meta = std::fs::symlink_metadata(&current)?;
        if components.peek().is_none() {
            if !meta.is_file() {
                return Err(AdapterError::NotAFile);
            }
            return Ok(meta);
        }
        if !meta.is_dir() {
            return Err(AdapterError::NotAFile);
        }
    }
    Err(AdapterError::NotAFile)
}

#[cfg(unix)]
fn same_file(a: &Metadata, b: &Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    a.dev() == b.dev() && a.ino() == b.ino()
}

#[cfg(not(unix))]
fn same_file(_: &Metadata, _: &Metadata) -> bool {
    true
}

impl Discovery {
    /// Add a source that is identified by its path.
    pub(crate) fn add_file(
        &mut self,
        provider: &'static str,
        root: &Path,
        path: PathBuf,
        native_session_id: String,
        t3_managed: bool,
    ) {
        let Some(locator) = path.to_str().map(str::to_owned) else {
            self.skipped += 1;
            return;
        };
        self.sources.push(DiscoveredSource {
            provider,
            locator,
            native_session_id,
            root: root.to_path_buf(),
            path,
            t3_managed,
        });
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_file_swapped_while_it_was_being_opened_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("dir");
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("t.jsonl");
        std::fs::write(&path, "other").unwrap();
        let other = File::open(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, "expected").unwrap();
        let rel = Path::new("dir/t.jsonl");

        let opened = File::open(&path).unwrap();
        assert!(verify_opened(&opened, root.path(), rel).is_ok());
        assert!(matches!(
            verify_opened(&other, root.path(), rel),
            Err(AdapterError::NotAFile)
        ));

        let moved = root.path().join("moved");
        std::fs::rename(&dir, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &dir).unwrap();
        assert!(matches!(
            verify_opened(&opened, root.path(), rel),
            Err(AdapterError::NotAFile)
        ));
    }
}
