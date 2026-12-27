//! Per-processor Embassy executors, FIFO jobs and completion handles.
//!
//! Mailboxes are task-context primitives. Interrupt handlers only need
//! the lock-free wake path through [`Runtime::pend`].
#![no_std]

extern crate alloc;

mod executor;
pub use executor::{Executor, Runtime};
pub use futures_channel::oneshot::{Canceled as JoinError, Receiver as JoinHandle};

use alloc::{boxed::Box, collections::VecDeque};
use core::{convert::Infallible, mem, pin::Pin};

use embassy_sync::{blocking_mutex::Mutex, signal::Signal};
use futures_channel::oneshot;
use maitake_sync::spin::Spinlock;

type Job = Pin<Box<dyn Future<Output = ()> + Send>>;

/// One processor's growable queue. Several processors may submit work.
/// Only the processor that takes the [`Worker`] can run the jobs.
pub struct Mailbox {
    queue: Mutex<Spinlock, Queue>,
    // Notifications can coalesce. Only the queue owns jobs.
    ready: Signal<Spinlock, ()>,
}

#[derive(Default)]
struct Queue {
    open: bool,
    worker: WorkerState,
    jobs: VecDeque<Job>,
}

#[derive(Default, PartialEq)]
enum WorkerState {
    #[default]
    Available,
    Claimed,
    Running,
    Stopped,
}

impl Default for Mailbox {
    fn default() -> Self {
        Self {
            queue: Mutex::new(Queue::default()),
            ready: Signal::new(),
        }
    }
}

impl Mailbox {
    /// Accept jobs once the processor has started, even before it polls.
    /// A late startup notification cannot reopen a stopped mailbox.
    pub fn open(&self) {
        self.queue
            .lock(|queue| queue.open = queue.worker != WorkerState::Stopped);
    }

    /// Open for submissions only after the worker has polled its service.
    /// Return false if the worker hasn't started, has stopped, or the queue
    /// is busy. Never spin on a CPU that might have stalled during startup.
    pub fn try_open_running(&self) -> bool {
        self.queue
            .try_lock(|queue| {
                if queue.worker != WorkerState::Running {
                    return false;
                }
                queue.open = true;
                true
            })
            .unwrap_or(false)
    }

    /// Claim this mailbox's only worker, before or after [`Self::open`].
    pub fn take_worker(&self) -> Option<Worker<'_>> {
        self.queue.lock(|queue| {
            if queue.worker != WorkerState::Available {
                return None;
            }
            queue.worker = WorkerState::Claimed;
            Some(Worker(self))
        })
    }

    /// Queue a future immediately, or return `None` if the mailbox is closed.
    ///
    /// Await the [`JoinHandle`] for the result. If the worker stops before
    /// sending it, the handle returns `Err(JoinError)`. Dropping or closing
    /// the handle leaves the job running.
    pub fn spawn<T: Send + 'static>(
        &self,
        future: impl Future<Output = T> + Send + 'static,
    ) -> Option<JoinHandle<T>> {
        let (sender, result) = oneshot::channel();
        let job: Job = Box::pin(async move {
            // A detached job still runs to completion.
            let _ = sender.send(future.await);
        });
        // Serialize submission with shutdown. Return rejected jobs to the
        // caller's stack so dropping the future can safely re-enter us.
        self.queue
            .lock(|queue| {
                if !queue.open {
                    return Err(job);
                }
                queue.jobs.push_back(job);
                Ok(())
            })
            .ok()?;
        self.ready.signal(());
        Some(result)
    }
}

/// The sole consumer of a mailbox. Dropping it permanently closes the queue.
#[must_use = "dropping the worker cancels its jobs"]
pub struct Worker<'a>(&'a Mailbox);

impl Worker<'_> {
    /// Run jobs one at a time. Dropping this future also drops the worker,
    /// even if it was never polled.
    pub async fn serve(self) -> Infallible {
        self.0
            .queue
            .lock(|queue| queue.worker = WorkerState::Running);
        loop {
            // Release the queue lock before polling a job. A producer that
            // races the empty check leaves a signal for the next wait.
            while let Some(job) = self.0.queue.lock(|queue| queue.jobs.pop_front()) {
                job.await;
            }
            self.0.ready.wait().await;
        }
    }
}

impl Drop for Worker<'_> {
    fn drop(&mut self) {
        let jobs = self.0.queue.lock(|queue| {
            queue.open = false;
            queue.worker = WorkerState::Stopped;
            mem::take(&mut queue.jobs)
        });
        // Release any registered worker waker and cancel queued senders
        // outside the lock. The service future owns the in-flight sender.
        self.0.ready.signal(());
        drop(jobs);
    }
}
