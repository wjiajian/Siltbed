//! The writer thread: the only owner of the writable [`TruthStore`].
//!
//! Everything that changes the store is a job sent here. API writes go before ingestion,
//! verification, and maintenance, so a low priority job must be one small step.

use std::collections::VecDeque;
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};

use siltbed_store::{StoreError, TruthStore};
use thiserror::Error;
use tokio::sync::{Notify, oneshot, watch};
use tracing::error;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Priority {
    /// Writes that an API request waits for.
    High,
    /// Ingestion, verification, and maintenance. Dropped on shutdown.
    Low,
}

#[derive(Debug, Error)]
pub enum WriterError {
    #[error(transparent)]
    Store(#[from] StoreError),
    /// The store was found corrupt earlier. Nothing is written until a restart.
    #[error("the truth store is corrupt; writing has stopped")]
    Halted,
    #[error("the writer is shutting down")]
    ShuttingDown,
    #[error("a writer job panicked")]
    JobPanicked,
}

/// Gets the store, or the reason why the job must not run.
type Job = Box<dyn FnOnce(Result<&mut TruthStore, WriterError>) + Send>;

#[derive(Default)]
struct Queues {
    high: VecDeque<Job>,
    low: VecDeque<Job>,
    halted: Option<&'static str>,
    closing: bool,
}

struct Shared {
    queues: Mutex<Queues>,
    wake: Condvar,
    seq: watch::Sender<i64>,
    cleanup: Notify,
}

impl Shared {
    fn queues(&self) -> MutexGuard<'_, Queues> {
        // Jobs run without this lock, so a panic cannot leave the queues half changed.
        self.queues.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Keeps the first reason: later errors only follow from it.
    fn halt(&self, reason: &'static str) {
        let mut queues = self.queues();
        if queues.halted.is_none() {
            queues.halted = Some(reason);
            error!(code = "store_corrupt", reason, "writing has stopped");
        }
    }
}

/// Sends jobs to the writer thread. Cheap to clone.
#[derive(Clone)]
pub struct WriterHandle {
    shared: Arc<Shared>,
}

/// Joins the writer thread. Keep it where the daemon shuts down.
pub struct WriterThread {
    handle: WriterHandle,
    thread: JoinHandle<()>,
}

/// Start the writer thread, which owns `truth` from now on.
pub fn spawn(truth: TruthStore) -> Result<(WriterHandle, WriterThread), WriterError> {
    let handle = WriterHandle {
        shared: Arc::new(Shared {
            queues: Mutex::default(),
            wake: Condvar::new(),
            seq: watch::Sender::new(truth.max_change_seq()?),
            cleanup: Notify::new(),
        }),
    };
    let shared = Arc::clone(&handle.shared);
    let thread = thread::Builder::new()
        .name("writer".into())
        .spawn(move || run(&shared, truth))
        .map_err(|err: io::Error| StoreError::Io(err))?;
    let writer = WriterThread {
        handle: handle.clone(),
        thread,
    };
    Ok((handle, writer))
}

impl WriterHandle {
    /// Run `job` on the writer thread and wait for its result.
    ///
    /// Once queued, the job runs even if the caller stops waiting, for example because the client
    /// has disconnected.
    pub async fn run<T, F>(&self, priority: Priority, job: F) -> Result<T, WriterError>
    where
        T: Send + 'static,
        F: FnOnce(&mut TruthStore) -> Result<T, StoreError> + Send + 'static,
    {
        self.enqueue(priority, job)
            .await
            .unwrap_or(Err(WriterError::JobPanicked))
    }

    /// [`Self::run`] for a thread of its own. It must not be called from async code.
    pub fn run_blocking<T, F>(&self, priority: Priority, job: F) -> Result<T, WriterError>
    where
        T: Send + 'static,
        F: FnOnce(&mut TruthStore) -> Result<T, StoreError> + Send + 'static,
    {
        self.enqueue(priority, job)
            .blocking_recv()
            .unwrap_or(Err(WriterError::JobPanicked))
    }

    /// The highest `change_log.seq` after each job. The index thread waits on this.
    pub fn changes(&self) -> watch::Receiver<i64> {
        self.shared.seq.subscribe()
    }

    /// Ask for the cleanup of deleted text soon, because a job has just cleared some.
    pub(crate) fn request_cleanup(&self) {
        self.shared.cleanup.notify_one();
    }

    /// Wait for [`Self::request_cleanup`]. A request made while nobody waits is kept.
    pub(crate) async fn cleanup_requested(&self) {
        self.shared.cleanup.notified().await;
    }

    /// Stop writing until a restart, because something else found the store corrupt.
    pub fn halt(&self, reason: &'static str) {
        self.shared.halt(reason);
    }

    pub fn halted_reason(&self) -> Option<&'static str> {
        self.shared.queues().halted
    }

    /// Queue `job` now, before returning. The receiver fails if the job panics.
    pub(crate) fn enqueue<T, F>(
        &self,
        priority: Priority,
        job: F,
    ) -> oneshot::Receiver<Result<T, WriterError>>
    where
        T: Send + 'static,
        F: FnOnce(&mut TruthStore) -> Result<T, StoreError> + Send + 'static,
    {
        let (reply, receiver) = oneshot::channel();
        let shared = Arc::clone(&self.shared);
        let job: Job = Box::new(move |truth| {
            let result = truth.and_then(|truth| Ok(job(truth)?));
            if let Err(WriterError::Store(err)) = &result
                && let Some(reason) = err.corruption()
            {
                shared.halt(reason);
            }
            // The caller may have stopped waiting.
            let _ = reply.send(result);
        });
        let mut queues = self.shared.queues();
        if queues.closing {
            drop(queues);
            job(Err(WriterError::ShuttingDown));
            return receiver;
        }
        match priority {
            Priority::High => queues.high.push_back(job),
            Priority::Low => queues.low.push_back(job),
        }
        drop(queues);
        self.shared.wake.notify_one();
        receiver
    }
}

impl WriterThread {
    /// Finish the high priority jobs, drop the others, and close the store.
    pub fn shut_down(self) {
        let dropped = {
            let mut queues = self.handle.shared.queues();
            queues.closing = true;
            std::mem::take(&mut queues.low)
        };
        self.handle.shared.wake.notify_one();
        for job in dropped {
            job(Err(WriterError::ShuttingDown));
        }
        if self.thread.join().is_err() {
            error!(
                code = "writer_thread_panicked",
                "the writer thread panicked"
            );
        }
    }
}

fn run(shared: &Shared, mut truth: TruthStore) {
    while let Some((job, halted)) = next_job(shared) {
        if halted.is_some() {
            job(Err(WriterError::Halted));
            continue;
        }
        // An open transaction rolls back as it is dropped, so the store stays usable.
        if catch_unwind(AssertUnwindSafe(|| job(Ok(&mut truth)))).is_err() {
            error!(code = "writer_job_panicked", "a writer job panicked");
        }
        match truth.max_change_seq() {
            Ok(seq) => {
                shared.seq.send_if_modified(|last| {
                    let changed = seq > *last;
                    *last = seq.max(*last);
                    changed
                });
            }
            Err(err) => {
                if let Some(reason) = err.corruption() {
                    shared.halt(reason);
                } else {
                    error!(code = "change_seq_unreadable", "cannot read the change log");
                }
            }
        }
    }
}

/// Wait for a job. `None` once the writer is closing and no high priority job is left.
fn next_job(shared: &Shared) -> Option<(Job, Option<&'static str>)> {
    let mut queues = shared.queues();
    loop {
        if let Some(job) = queues.high.pop_front() {
            return Some((job, queues.halted));
        }
        if queues.closing {
            return None;
        }
        if let Some(job) = queues.low.pop_front() {
            return Some((job, queues.halted));
        }
        queues = shared
            .wake
            .wait(queues)
            .unwrap_or_else(PoisonError::into_inner);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use siltbed_core::paths::SiltbedPaths;
    use siltbed_store::{EnsureProjectOutcome, ProjectIdentity};

    use super::*;

    fn start() -> (tempfile::TempDir, WriterHandle, WriterThread) {
        let dir = tempfile::tempdir().unwrap();
        let truth = TruthStore::open_or_init(&SiltbedPaths::from_root(dir.path())).unwrap();
        let (handle, thread) = spawn(truth).unwrap();
        (dir, handle, thread)
    }

    /// Keep the writer busy until the sender is dropped.
    fn block(handle: &WriterHandle) -> mpsc::Sender<()> {
        let (release, blocked) = mpsc::channel::<()>();
        let (started, running) = mpsc::channel();
        drop(handle.enqueue(Priority::High, move |_| {
            started.send(()).unwrap();
            let _ = blocked.recv();
            Ok(())
        }));
        running.recv().unwrap();
        release
    }

    #[test]
    fn high_priority_jobs_go_first_and_each_queue_keeps_its_order() {
        let (_dir, handle, thread) = start();
        let release = block(&handle);
        let (log, order) = mpsc::channel();
        let mut waiting = Vec::new();
        for (priority, name) in [
            (Priority::Low, "low 1"),
            (Priority::High, "high 1"),
            (Priority::Low, "low 2"),
            (Priority::High, "high 2"),
        ] {
            let log = log.clone();
            waiting.push(handle.enqueue(priority, move |_| {
                log.send(name).unwrap();
                Ok(())
            }));
        }
        drop(release);
        for reply in waiting {
            reply.blocking_recv().unwrap().unwrap();
        }
        assert_eq!(
            order.try_iter().collect::<Vec<_>>(),
            ["high 1", "high 2", "low 1", "low 2"]
        );
        thread.shut_down();
    }

    #[test]
    fn a_panicking_job_fails_alone() {
        let (_dir, handle, thread) = start();
        let failed = handle.run_blocking(Priority::Low, |_| -> Result<(), StoreError> {
            panic!("expected by the test")
        });
        assert!(matches!(failed, Err(WriterError::JobPanicked)));
        assert_eq!(handle.halted_reason(), None);
        handle
            .run_blocking(Priority::Low, |truth| truth.max_change_seq())
            .unwrap();
        thread.shut_down();
    }

    #[test]
    fn corruption_stops_all_later_jobs_but_other_errors_do_not() {
        let (_dir, handle, thread) = start();
        let other = handle.run_blocking(Priority::High, |_| -> Result<(), _> {
            Err(StoreError::StoreMissing)
        });
        assert!(matches!(
            other,
            Err(WriterError::Store(StoreError::StoreMissing))
        ));
        assert_eq!(handle.halted_reason(), None);

        let corrupt = handle.run_blocking(Priority::Low, |_| -> Result<(), _> {
            Err(StoreError::StoreCorrupt { reason: "test" })
        });
        assert!(matches!(corrupt, Err(WriterError::Store(_))));
        assert_eq!(handle.halted_reason(), Some("test"));
        let refused = handle.run_blocking(Priority::High, |_| Ok(()));
        assert!(matches!(refused, Err(WriterError::Halted)));
        thread.shut_down();
    }

    #[test]
    fn shutting_down_finishes_high_priority_jobs_and_drops_the_others() {
        let (_dir, handle, thread) = start();
        let release = block(&handle);
        let high = handle.enqueue(Priority::High, |_| Ok(1));
        let low = handle.enqueue(Priority::Low, |_| Ok(2));
        let closing = thread::spawn(move || thread.shut_down());
        assert!(matches!(
            low.blocking_recv().unwrap(),
            Err(WriterError::ShuttingDown)
        ));
        drop(release);
        assert_eq!(high.blocking_recv().unwrap().unwrap(), 1);
        closing.join().unwrap();
        let late = handle.run_blocking(Priority::High, |_| Ok(()));
        assert!(matches!(late, Err(WriterError::ShuttingDown)));
    }

    #[test]
    fn a_change_is_announced() {
        let (_dir, handle, thread) = start();
        let mut changes = handle.changes();
        changes.mark_unchanged();
        handle
            .run_blocking(Priority::Low, |truth| truth.max_change_seq())
            .unwrap();
        assert!(!changes.has_changed().unwrap());

        let (before, after) = handle
            .run_blocking(Priority::High, |truth| {
                let before = truth.max_change_seq()?;
                let identity = ProjectIdentity {
                    cwd: Some("/work/example".into()),
                    ..ProjectIdentity::default()
                };
                let outcome = truth.ensure_project(&identity, 1_000)?;
                assert!(matches!(outcome, EnsureProjectOutcome::Resolved(_)));
                Ok((before, truth.max_change_seq()?))
            })
            .unwrap();
        // The next job starts only after the change was announced.
        handle.run_blocking(Priority::High, |_| Ok(())).unwrap();
        assert_eq!(changes.has_changed().unwrap(), after > before);
        assert_eq!(*changes.borrow(), after);
        thread.shut_down();
    }
}
