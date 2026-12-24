//! Bounded pool of read-only SQLite connections (up to 4 truth + index pairs, §3.13).
//!
//! Connections are opened lazily on demand, reused across requests, and executed on
//! `tokio::task::spawn_blocking`. Whenever `index.db` is recreated or rebuilt, cached
//! read-only index handles are dropped and reopened against the new file.

use std::sync::{Arc, Mutex, PoisonError};

use siltbed_core::paths::SiltbedPaths;
use siltbed_store::{IndexStore, StoreError, StoreIdentity, TruthStore};
use tokio::sync::Semaphore;
use tracing::warn;

use crate::error::store_error_code;

/// Maximum number of concurrent read-only connection pairs (§3.13).
pub const MAX_READER_CONNECTIONS: usize = 4;

#[derive(Debug)]
pub(crate) enum ReadError {
    IndexNotReady,
    Store(StoreError),
    TaskFailed,
}

impl From<StoreError> for ReadError {
    fn from(err: StoreError) -> Self {
        match err {
            StoreError::IndexMismatch { .. } | StoreError::InvalidIndexPath { .. } => {
                Self::IndexNotReady
            }
            other => Self::Store(other),
        }
    }
}

struct CachedIndex {
    store: IndexStore,
    generation: u64,
    #[cfg(unix)]
    file_id: Option<(u64, u64)>,
}

struct ReaderSlot {
    truth: TruthStore,
    index: Option<CachedIndex>,
}

/// Pool of up to [`MAX_READER_CONNECTIONS`] lazily opened read-only connection pairs.
#[derive(Clone)]
pub(crate) struct ReaderPool {
    paths: SiltbedPaths,
    identity: StoreIdentity,
    permits: Arc<Semaphore>,
    idle: Arc<Mutex<Vec<ReaderSlot>>>,
}

impl ReaderPool {
    pub(crate) fn new(paths: SiltbedPaths, identity: StoreIdentity) -> Self {
        Self {
            paths,
            identity,
            permits: Arc::new(Semaphore::new(MAX_READER_CONNECTIONS)),
            idle: Arc::new(Mutex::new(Vec::with_capacity(MAX_READER_CONNECTIONS))),
        }
    }

    /// Drop every cached read-only `IndexStore` currently sitting idle in the pool so unlinked
    /// old index files are closed immediately after a rebuild or purge cleanup.
    pub(crate) fn drop_idle_indexes(&self) {
        let mut slots = self.idle.lock().unwrap_or_else(PoisonError::into_inner);
        for slot in slots.iter_mut() {
            slot.index = None;
        }
    }

    /// Run a read-only query against `store.db` on the blocking pool.
    pub(crate) async fn with_truth<T, F>(&self, f: F) -> Result<T, ReadError>
    where
        T: Send + 'static,
        F: FnOnce(&TruthStore) -> Result<T, StoreError> + Send + 'static,
    {
        let permit = self
            .permits
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| ReadError::TaskFailed)?;
        let paths = self.paths.clone();
        let idle = Arc::clone(&self.idle);

        tokio::task::spawn_blocking(move || {
            let _permit_guard = permit;
            let slot = take_or_open_slot(&idle, &paths)?;
            let res = f(&slot.truth);
            let keep = !matches!(&res, Err(err) if err.corruption().is_some());
            if keep {
                return_slot(&idle, slot);
            }
            res.map_err(ReadError::from)
        })
        .await
        .map_err(|_| ReadError::TaskFailed)?
    }

    /// Run a read-only query against both `store.db` and `index.db` on the blocking pool.
    ///
    /// Automatically replaces the cached read-only `IndexStore` whenever `current_generation`
    /// advances or the on-disk inode of `index.db` changes.
    pub(crate) async fn with_truth_and_index<T, F>(
        &self,
        current_generation: u64,
        f: F,
    ) -> Result<T, ReadError>
    where
        T: Send + 'static,
        F: FnOnce(&TruthStore, &IndexStore) -> Result<T, StoreError> + Send + 'static,
    {
        let permit = self
            .permits
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| ReadError::TaskFailed)?;
        let paths = self.paths.clone();
        let identity = self.identity.clone();
        let idle = Arc::clone(&self.idle);

        tokio::task::spawn_blocking(move || {
            let _permit_guard = permit;
            let mut slot = take_or_open_slot(&idle, &paths)?;

            let disk_file_id = index_file_id(&paths);
            let needs_reopen = match slot.index.as_ref() {
                Some(cached) if cached.generation == current_generation => {
                    #[cfg(unix)]
                    {
                        disk_file_id.is_none() || cached.file_id != disk_file_id
                    }
                    #[cfg(not(unix))]
                    {
                        false
                    }
                }
                _ => true,
            };

            if needs_reopen {
                // Close any old descriptor before opening the replacement file.
                slot.index = None;
                match IndexStore::open_read_only(&paths, &identity) {
                    Ok(index) => {
                        slot.index = Some(CachedIndex {
                            store: index,
                            generation: current_generation,
                            #[cfg(unix)]
                            file_id: index_file_id(&paths),
                        });
                    }
                    Err(err) => {
                        warn!(code = store_error_code(&err), "read-only index open failed");
                        return_slot(&idle, slot);
                        return Err(map_index_open_err(err));
                    }
                }
            }

            let res = match slot.index.as_ref() {
                Some(cached) => f(&slot.truth, &cached.store),
                None => return Err(ReadError::IndexNotReady),
            };

            match &res {
                Err(StoreError::IndexMismatch { .. } | StoreError::InvalidIndexPath { .. }) => {
                    slot.index = None;
                }
                Err(StoreError::Sqlite(_)) => {
                    // Drop the cached index handle so the next request re-verifies against disk.
                    slot.index = None;
                }
                _ => {}
            }

            let damaged = matches!(&res, Err(err) if err.corruption().is_some());
            // The error does not say which database is damaged. The index can be rebuilt, so it
            // must not stop all writing.
            if damaged && matches!(slot.truth.integrity_check(), Ok(true)) {
                slot.index = None;
                return_slot(&idle, slot);
                return Err(ReadError::IndexNotReady);
            }
            if !damaged {
                return_slot(&idle, slot);
            }
            res.map_err(ReadError::from)
        })
        .await
        .map_err(|_| ReadError::TaskFailed)?
    }
}

fn take_or_open_slot(
    idle: &Mutex<Vec<ReaderSlot>>,
    paths: &SiltbedPaths,
) -> Result<ReaderSlot, ReadError> {
    if let Some(slot) = idle.lock().unwrap_or_else(PoisonError::into_inner).pop() {
        return Ok(slot);
    }
    let truth = TruthStore::open_read_only(&paths.store_db())?;
    Ok(ReaderSlot { truth, index: None })
}

fn return_slot(idle: &Mutex<Vec<ReaderSlot>>, slot: ReaderSlot) {
    let mut slots = idle.lock().unwrap_or_else(PoisonError::into_inner);
    if slots.len() < MAX_READER_CONNECTIONS {
        slots.push(slot);
    }
}

fn map_index_open_err(err: StoreError) -> ReadError {
    match err {
        StoreError::IndexMismatch { .. }
        | StoreError::InvalidIndexPath { .. }
        | StoreError::Io(_)
        | StoreError::CorruptData { .. } => ReadError::IndexNotReady,
        other => ReadError::Store(other),
    }
}

#[cfg(unix)]
pub(crate) fn index_file_id(paths: &SiltbedPaths) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(paths.index_db()).ok()?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return None;
    }
    Some((meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
pub(crate) fn index_file_id(_paths: &SiltbedPaths) -> Option<(u64, u64)> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn damage_is_blamed_on_the_store_only_if_the_store_is_damaged() {
        let dir = tempfile::tempdir().unwrap();
        let paths = SiltbedPaths::from_root(dir.path());
        let truth = TruthStore::open_or_init(&paths).unwrap();
        let identity = truth.identity().unwrap();
        drop(IndexStore::open(&paths, &identity).unwrap());
        drop(truth);
        let pool = ReaderPool::new(paths.clone(), identity);
        let read = || {
            pool.with_truth_and_index(0, |_, _| -> Result<(), _> {
                Err(StoreError::StoreCorrupt {
                    reason: "sqlite_corrupt",
                })
            })
        };
        assert!(matches!(read().await, Err(ReadError::IndexNotReady)));

        // Damage every page but the first one.
        let mut bytes = std::fs::read(paths.store_db()).unwrap();
        bytes[4096..].fill(0xff);
        std::fs::write(paths.store_db(), &bytes).unwrap();
        assert!(matches!(
            read().await,
            Err(ReadError::Store(StoreError::StoreCorrupt { .. }))
        ));
    }
}
