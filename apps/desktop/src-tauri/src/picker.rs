//! Platform native directory picker (`NSOpenPanel` on macOS, §17.4).
//!
//! Security & UX invariants:
//! - Opens an existing-directory-only modal picker (`canChooseFiles = false`,
//!   `canChooseDirectories = true`, `allowsMultipleSelection = false`).
//! - Shows hidden directories (`showsHiddenFiles = true`) because AI tool data lives in
//!   dotfiles such as `~/.claude`, `~/.codex`, `~/.gemini`, and `~/.t3`.
//! - Starts at the current source directory when it exists on disk (falling back to its
//!   existing parent directory when absent).
//! - Runs strictly on the macOS `AppKit` main thread via `AppHandle::run_on_main_thread`,
//!   attaching as a sheet to the active window when present, and completes a single-use
//!   oneshot channel so the callback can settle at most once.
//! - Uses `objc2-app-kit` directly without `tauri-plugin-dialog` or any extra Tauri capability.
//! - Non-macOS targets unconditionally return [`DirectoryPickOutcome::Unavailable`].

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use siltbed_app::{DirectoryPickFuture, DirectoryPickOutcome, DirectoryPicker};
use tokio::sync::oneshot;

/// Resolve the best existing initial directory to pass to `NSOpenPanel`.
///
/// Prefers `initial_dir` itself when it is an existing directory, otherwise walks up one parent
/// if that parent exists as a directory; returns `None` if neither exists.
pub(crate) fn resolve_initial_dir(initial_dir: Option<&Path>) -> Option<PathBuf> {
    let dir = initial_dir?;
    if dir.is_dir() {
        return Some(dir.to_path_buf());
    }
    dir.parent()
        .filter(|parent| parent.is_dir())
        .map(Path::to_path_buf)
}

/// Single-shot completion wrapper guaranteeing a modal panel callback settles at most once.
pub(crate) struct OncePickerResponder {
    tx: Mutex<Option<oneshot::Sender<DirectoryPickOutcome>>>,
}

impl OncePickerResponder {
    pub(crate) fn pair() -> (Arc<Self>, oneshot::Receiver<DirectoryPickOutcome>) {
        let (tx, rx) = oneshot::channel();
        (
            Arc::new(Self {
                tx: Mutex::new(Some(tx)),
            }),
            rx,
        )
    }

    pub(crate) fn complete(&self, outcome: DirectoryPickOutcome) -> bool {
        let sender = self
            .tx
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(tx) = sender {
            let _ = tx.send(outcome);
            true
        } else {
            false
        }
    }
}

/// Real platform directory picker used by the Tauri desktop shell (§17.4).
#[derive(Default)]
pub struct PlatformDirectoryPicker {
    app_handle: OnceLock<tauri::AppHandle>,
}

impl PlatformDirectoryPicker {
    pub fn new() -> Self {
        Self {
            app_handle: OnceLock::new(),
        }
    }

    /// Bind the Tauri [`tauri::AppHandle`] once during `.setup(...)` so `NSOpenPanel` can be
    /// dispatched onto the `AppKit` main thread.
    pub fn set_app_handle(&self, handle: tauri::AppHandle) {
        let _ = self.app_handle.set(handle);
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::path::PathBuf;
    use std::sync::Arc;

    use block2::RcBlock;
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSApplication, NSModalResponse, NSModalResponseOK, NSOpenPanel};
    use objc2_foundation::{NSString, NSURL};
    use siltbed_app::DirectoryPickOutcome;

    use super::OncePickerResponder;

    pub(super) async fn pick_macos(
        app_handle: tauri::AppHandle,
        initial_dir: Option<PathBuf>,
    ) -> DirectoryPickOutcome {
        let (responder, rx) = OncePickerResponder::pair();
        let responder_main = Arc::clone(&responder);

        let scheduled = app_handle.run_on_main_thread(move || {
            let Some(mtm) = MainThreadMarker::new() else {
                let _ = responder_main.complete(DirectoryPickOutcome::Unavailable);
                return;
            };

            let panel = NSOpenPanel::openPanel(mtm);
            panel.setCanChooseFiles(false);
            panel.setCanChooseDirectories(true);
            panel.setAllowsMultipleSelection(false);
            panel.setShowsHiddenFiles(true);
            panel.setCanCreateDirectories(false);

            if let Some(dir) = initial_dir.as_deref().and_then(|p| p.to_str()) {
                let ns_path = NSString::from_str(dir);
                let url = NSURL::fileURLWithPath_isDirectory_relativeToURL(&ns_path, true, None);
                panel.setDirectoryURL(Some(&url));
            }

            let panel_for_cb = panel.clone();
            let responder_cb = Arc::clone(&responder_main);
            let handler = RcBlock::new(move |response: NSModalResponse| {
                let outcome = if response == NSModalResponseOK {
                    panel_for_cb
                        .URL()
                        .filter(|url| url.isFileURL())
                        .and_then(|url| url.path())
                        .map_or(DirectoryPickOutcome::Cancelled, |path| {
                            DirectoryPickOutcome::Selected(PathBuf::from(path.to_string()))
                        })
                } else {
                    DirectoryPickOutcome::Cancelled
                };
                let _ = responder_cb.complete(outcome);
            });

            let app = NSApplication::sharedApplication(mtm);
            let host_window = app.keyWindow().or_else(|| app.mainWindow());
            if let Some(window) = host_window {
                panel.beginSheetModalForWindow_completionHandler(&window, &handler);
            } else {
                panel.beginWithCompletionHandler(&handler);
            }
        });

        if scheduled.is_err() {
            let _ = responder.complete(DirectoryPickOutcome::Unavailable);
            return DirectoryPickOutcome::Unavailable;
        }

        rx.await.unwrap_or(DirectoryPickOutcome::Cancelled)
    }
}

impl DirectoryPicker for PlatformDirectoryPicker {
    fn pick_directory<'a>(&'a self, initial_dir: Option<&'a Path>) -> DirectoryPickFuture<'a> {
        #[cfg(target_os = "macos")]
        {
            let resolved_initial = resolve_initial_dir(initial_dir);
            let handle = self.app_handle.get().cloned();
            Box::pin(async move {
                let Some(app_handle) = handle else {
                    return DirectoryPickOutcome::Unavailable;
                };
                macos::pick_macos(app_handle, resolved_initial).await
            })
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = initial_dir;
            Box::pin(async { DirectoryPickOutcome::Unavailable })
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn resolve_initial_dir_prefers_existing_dir_then_existing_parent() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let existing = tmp.path().join("existing");
        fs::create_dir_all(&existing).expect("mkdir");
        let missing_child = tmp.path().join("missing_child");
        let missing_deep = tmp.path().join("no_parent").join("missing_leaf");

        assert_eq!(
            resolve_initial_dir(Some(&existing)),
            Some(existing.clone()),
            "existing directory should be used directly"
        );
        assert_eq!(
            resolve_initial_dir(Some(&missing_child)),
            Some(tmp.path().to_path_buf()),
            "missing directory should fall back to existing parent"
        );
        assert_eq!(resolve_initial_dir(Some(&missing_deep)), None);
        assert_eq!(resolve_initial_dir(None), None);
    }

    #[tokio::test]
    async fn once_picker_responder_completes_at_most_once() {
        let (responder, rx) = OncePickerResponder::pair();
        let chosen = PathBuf::from("/tmp/chosen");
        assert!(responder.complete(DirectoryPickOutcome::Selected(chosen.clone())));
        assert!(!responder.complete(DirectoryPickOutcome::Cancelled));
        assert_eq!(rx.await.unwrap(), DirectoryPickOutcome::Selected(chosen));
    }

    #[tokio::test]
    async fn unbound_picker_returns_unavailable_without_opening_modal() {
        let picker = PlatformDirectoryPicker::new();
        let outcome = picker.pick_directory(None).await;
        assert_eq!(outcome, DirectoryPickOutcome::Unavailable);
    }
}
