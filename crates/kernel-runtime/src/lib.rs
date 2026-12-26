//! FIFO jobs for a processor and completion handles for their submitters.
//!
//! These are task-context primitives. No interrupt handler takes a mailbox
//! lock. Embassy clones the worker's waker under its signal lock, so use
//! executor wakers whose clone cannot re-enter the signal.
#![no_std]

extern crate alloc;

use alloc::{boxed::Box, collections::VecDeque};
use core::{
    convert::Infallible,
    mem,
    pin::Pin,
    task::{Context, Poll},
};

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
        Some(JoinHandle(result))
    }
}

/// The sole consumer of a mailbox. Dropping it permanently closes the queue.
#[must_use = "dropping the worker cancels its jobs"]
pub struct Worker<'a>(&'a Mailbox);

impl Worker<'_> {
    /// Run jobs one at a time. Dropping this future also drops the worker,
    /// even if it was never polled.
    pub async fn serve(self) -> Infallible {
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

/// Why a job couldn't return its result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JoinError {
    /// The worker stopped before the job completed.
    Cancelled,
}

/// Await a job's result. Dropping the handle leaves the job running.
#[must_use = "dropping the handle detaches the job"]
pub struct JoinHandle<T>(oneshot::Receiver<T>);

impl<T> Future for JoinHandle<T> {
    type Output = Result<T, JoinError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.get_mut().0)
            .poll(cx)
            .map_err(|_| JoinError::Cancelled)
    }
}
