//! Best-effort filesystem watcher for vendor home directories (§3.13).
//!
//! Watch setup or runtime failures only affect timeliness: each round retries watching any
//! configured vendor directory that is not yet registered, and the 60 s fallback still collects.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use siltbed_adapters::VendorHomes;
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

    /// Ensure all currently existing vendor root directories are watched; retry failed or
    /// newly created directories on every call (§3.13).
    pub(crate) fn ensure_watches(&mut self, homes: &VendorHomes) {
        let targets = existing_vendor_dirs(homes);

        // Drop stale entries for directories that disappeared so they are re-watched if recreated.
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
            if self.watched.contains(&dir) {
                continue;
            }
            match watcher.watch(&dir, RecursiveMode::Recursive) {
                Ok(()) => {
                    self.watched.insert(dir);
                }
                Err(_) => {
                    warn!(
                        code = "watcher_watch_failed",
                        "failed to watch vendor directory"
                    );
                }
            }
        }
    }
}

fn existing_vendor_dirs(homes: &VendorHomes) -> HashSet<PathBuf> {
    let mut out = HashSet::new();
    // T3 also keeps whole worktrees in its home. Builds there would wake the collector all the time.
    let t3 = homes.t3.as_ref().map(|dir| dir.join("userdata"));
    for dir in [&homes.claude, &homes.codex, &homes.gemini, &t3]
        .into_iter()
        .flatten()
    {
        if std::fs::metadata(dir).is_ok_and(|meta| meta.is_dir()) {
            out.insert(dir.clone());
        }
    }
    out
}
