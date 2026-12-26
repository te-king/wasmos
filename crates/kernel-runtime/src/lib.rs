//! FIFO jobs for a processor and completion handles for their submitters.
//!
//! These are task-context primitives. No interrupt handler takes a mailbox
//! or completion lock. Embassy clones wakers under its signal lock, so use
//! executor wakers whose clone cannot re-enter the signal.
#![no_std]

extern crate alloc;

use alloc::{boxed::Box, collections::VecDeque, sync::Arc};
use core::{
    convert::Infallible,
    pin::Pin,
    sync::atomic::{AtomicBool, Ordering},
    task::{Context, Poll},
};

use embassy_sync::{blocking_mutex::Mutex, signal::Signal};
use maitake_sync::spin::Spinlock;

type Job = Pin<Box<dyn Future<Output = ()> + Send>>;

/// One processor's growable queue. Several processors may submit work,
/// but only the owning processor runs [`Self::serve`].
pub struct Mailbox {
    open: AtomicBool,
    jobs: Mutex<Spinlock, VecDeque<Job>>,
    // Notifications can coalesce. Only the queue owns jobs.
    ready: Signal<Spinlock, ()>,
}

impl Default for Mailbox {
    fn default() -> Self {
        Self {
            open: AtomicBool::new(false),
            jobs: Mutex::new(VecDeque::new()),
            ready: Signal::new(),
        }
    }
}

impl Mailbox {
    /// Accept jobs once the processor has started, even before it polls.
    pub fn open(&self) {
        self.open.store(true, Ordering::Release);
    }

    /// Queue a future immediately, or return `None` if the CPU hasn't started.
    pub fn spawn<T: Send + 'static>(
        &self,
        future: impl Future<Output = T> + Send + 'static,
    ) -> Option<JoinHandle<T>> {
        if !self.open.load(Ordering::Acquire) {
            return None;
        }
        // Exactly one producer and one result per job, so no signal can
        // overwrite an earlier output.
        let result = Arc::new(Signal::new());
        let sender = result.clone();
        let job: Job = Box::pin(async move { sender.signal(future.await) });
        self.jobs.lock(|jobs| jobs.push_back(job));
        self.ready.signal(());
        Some(JoinHandle { result })
    }

    /// Run as the sole worker on this processor, one job at a time.
    pub async fn serve(&self) -> Infallible {
        loop {
            // Release the queue lock before polling a job. A producer that
            // races the empty check leaves a signal for the next wait.
            while let Some(job) = self.jobs.lock(VecDeque::pop_front) {
                job.await;
            }
            self.ready.wait().await;
        }
    }
}

/// Await a job's result. Dropping the handle leaves the job running.
#[must_use = "dropping the handle detaches the job"]
pub struct JoinHandle<T> {
    result: Arc<Signal<Spinlock, T>>,
}

impl<T> Future for JoinHandle<T> {
    type Output = T;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<T> {
        self.result.poll_wait(cx)
    }
}
