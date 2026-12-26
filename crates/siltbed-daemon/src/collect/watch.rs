//! Best-effort filesystem watcher for enabled conversation source directories (§3.13, §8.1, §8.3).
//!
//! Watch setup or runtime failures only affect timeliness: each round retries watching any
//! configured directory that is not yet registered, and the 60 s fallback still collects.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use tracing::warn;

type DirtyCallback = Arc<dyn Fn() + Send + Sync>;

pub(crate) struct DirWatcher {
    watcher: Option<RecommendedWatcher>,
    watched: HashSet<PathBuf>,
    on_dirty: DirtyCallback,
}

impl DirWatcher {
    pub(crate) fn new(on_dirty: DirtyCallback) -> Self {
        Self {
            watcher: None,
            watched: HashSet::new(),
            on_dirty,
        }
    }

    /// Synchronize active watches with `targets`: unwatch any directory no longer in `targets`
    /// (e.g. a disabled or moved source) and watch all existing directories in `targets` (§8.3).
    pub(crate) fn ensure_watches(&mut self, targets: &HashSet<PathBuf>) {
        // Drop stale entries for directories that were disabled, moved, or disappeared.
        let stale: Vec<PathBuf> = self
            .watched
            .iter()
            .filter(|dir| !targets.contains(*dir))
            .cloned()
            .collect();
        for dir in stale {
            if let Some(watcher) = self.watcher.as_mut() {
                let _ = watcher.unwatch(&dir);
            }
            self.watched.remove(&dir);
        }

        if targets.is_empty() {
            return;
        }

        if self.watcher.is_none() {
            let on_dirty = Arc::clone(&self.on_dirty);
            let Ok(watcher) =
                notify::recommended_watcher(move |res: notify::Result<Event>| match res {
                    Ok(event) => {
                        // Ignore pure read/open events so our own scans do not self-trigger.
                        if !matches!(event.kind, EventKind::Access(_)) {
                            on_dirty();
                        }
                    }
                    Err(_) => {
                        warn!(code = "watcher_event_error", "filesystem watcher error");
                    }
                })
            else {
                warn!(
                    code = "watcher_init_failed",
                    "failed to initialize filesystem watcher"
                );
                return;
            };
            self.watcher = Some(watcher);
        }

        let Some(watcher) = self.watcher.as_mut() else {
            return;
        };
        for dir in targets {
            if self.watched.contains(dir) {
                continue;
            }
            match watcher.watch(dir, RecursiveMode::Recursive) {
                Ok(()) => {
                    self.watched.insert(dir.clone());
                }
                Err(_) => {
                    warn!(
                        code = "watcher_watch_failed",
                        "failed to watch source directory"
                    );
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn watched_dirs(&self) -> HashSet<PathBuf> {
        self.watched.clone()
    }
}
