#![allow(clippy::too_many_lines)]

mod app;
mod bindings;
mod d2;
mod d3;
mod d4;
mod dependencies;
mod gate;
mod r2;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use siltbed_core::paths::SiltbedPaths;
use tokio::sync::{Notify, oneshot};

use crate::gate::{PresenceCheck, PresenceFuture, PresenceOutcome, WallClock};

pub(crate) fn short_temp_paths(prefix: &str) -> (tempfile::TempDir, SiltbedPaths) {
    let dir = tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in("/tmp")
        .expect("create short /tmp dir for macOS UDS limit");
    let paths = SiltbedPaths::from_root(dir.path().join("r"));
    (dir, paths)
}

#[derive(Debug)]
pub(crate) struct MockClock {
    now_ms: AtomicI64,
}

impl MockClock {
    pub(crate) fn new(initial_ms: i64) -> Self {
        Self {
            now_ms: AtomicI64::new(initial_ms),
        }
    }

    pub(crate) fn set(&self, ms: i64) {
        self.now_ms.store(ms, Ordering::SeqCst);
    }

    pub(crate) fn advance(&self, delta_ms: i64) -> i64 {
        self.now_ms.fetch_add(delta_ms, Ordering::SeqCst) + delta_ms
    }
}

impl WallClock for MockClock {
    fn now_ms(&self) -> i64 {
        self.now_ms.load(Ordering::SeqCst)
    }
}

/// Deterministic scripted [`PresenceCheck`] test double (exists ONLY in `#[cfg(test)]`).
#[derive(Debug)]
pub(crate) struct ScriptedPresence {
    outcomes: Mutex<VecDeque<PresenceOutcome>>,
    default: PresenceOutcome,
    prompts: Mutex<Vec<String>>,
    calls: AtomicUsize,
}

impl ScriptedPresence {
    pub(crate) fn always(outcome: PresenceOutcome) -> Self {
        Self {
            outcomes: Mutex::new(VecDeque::new()),
            default: outcome,
            prompts: Mutex::new(Vec::new()),
            calls: AtomicUsize::new(0),
        }
    }

    pub(crate) fn sequence(outcomes: impl IntoIterator<Item = PresenceOutcome>) -> Self {
        Self {
            outcomes: Mutex::new(outcomes.into_iter().collect()),
            default: PresenceOutcome::Cancelled,
            prompts: Mutex::new(Vec::new()),
            calls: AtomicUsize::new(0),
        }
    }

    pub(crate) fn call_count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    pub(crate) fn prompts(&self) -> Vec<String> {
        self.prompts.lock().unwrap().clone()
    }
}

impl PresenceCheck for ScriptedPresence {
    fn verify<'a>(&'a self, prompt: &'a str) -> PresenceFuture<'a> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.prompts.lock().unwrap().push(prompt.to_string());
        let outcome = self
            .outcomes
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(self.default);
        Box::pin(async move { outcome })
    }
}

/// Controllable [`PresenceCheck`] that pauses until the test explicitly releases it,
/// optionally advancing a [`MockClock`] right before returning.
pub(crate) struct BlockingPresence {
    entered: Notify,
    release: Mutex<Option<oneshot::Receiver<PresenceOutcome>>>,
    calls: AtomicUsize,
    prompts: Mutex<Vec<String>>,
}

impl BlockingPresence {
    pub(crate) fn new() -> (Arc<Self>, oneshot::Sender<PresenceOutcome>) {
        let (tx, rx) = oneshot::channel();
        let me = Arc::new(Self {
            entered: Notify::new(),
            release: Mutex::new(Some(rx)),
            calls: AtomicUsize::new(0),
            prompts: Mutex::new(Vec::new()),
        });
        (me, tx)
    }

    pub(crate) async fn wait_entered(&self) {
        if self.calls.load(Ordering::SeqCst) > 0 {
            return;
        }
        self.entered.notified().await;
    }

    pub(crate) fn call_count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl PresenceCheck for BlockingPresence {
    fn verify<'a>(&'a self, prompt: &'a str) -> PresenceFuture<'a> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.prompts.lock().unwrap().push(prompt.to_string());
        let rx = self.release.lock().unwrap().take();
        self.entered.notify_waiters();
        Box::pin(async move {
            match rx {
                Some(rx) => rx.await.unwrap_or(PresenceOutcome::Cancelled),
                None => PresenceOutcome::Cancelled,
            }
        })
    }
}

/// Multi-call controllable [`PresenceCheck`] where each invocation awaits its own `oneshot` sender.
pub(crate) struct QueuedBlockingPresence {
    entered: Notify,
    receivers: Mutex<VecDeque<oneshot::Receiver<PresenceOutcome>>>,
    calls: AtomicUsize,
}

impl QueuedBlockingPresence {
    pub(crate) fn new(count: usize) -> (Arc<Self>, Vec<oneshot::Sender<PresenceOutcome>>) {
        let mut senders = Vec::with_capacity(count);
        let mut receivers = VecDeque::with_capacity(count);
        for _ in 0..count {
            let (tx, rx) = oneshot::channel();
            senders.push(tx);
            receivers.push_back(rx);
        }
        let me = Arc::new(Self {
            entered: Notify::new(),
            receivers: Mutex::new(receivers),
            calls: AtomicUsize::new(0),
        });
        (me, senders)
    }

    pub(crate) async fn wait_calls(&self, target: usize) {
        loop {
            let notified = self.entered.notified();
            if self.calls.load(Ordering::SeqCst) >= target {
                return;
            }
            notified.await;
        }
    }

    pub(crate) fn call_count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl PresenceCheck for QueuedBlockingPresence {
    fn verify<'a>(&'a self, _prompt: &'a str) -> PresenceFuture<'a> {
        let rx = self.receivers.lock().unwrap().pop_front();
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.entered.notify_waiters();
        Box::pin(async move {
            match rx {
                Some(rx) => rx.await.unwrap_or(PresenceOutcome::Cancelled),
                None => PresenceOutcome::Cancelled,
            }
        })
    }
}
