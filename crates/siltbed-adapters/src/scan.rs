//! Walking the vendors' directories. Symbolic links are never followed, nor reported.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::{DiscoveredSource, Discovery};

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

impl Discovery {
    /// Add a source that is identified by its path.
    pub(crate) fn add_file(&mut self, provider: &'static str, path: PathBuf, t3_managed: bool) {
        let Some(locator) = path.to_str().map(str::to_owned) else {
            self.skipped += 1;
            return;
        };
        self.sources.push(DiscoveredSource {
            provider,
            locator,
            path,
            t3_managed,
        });
    }
}
