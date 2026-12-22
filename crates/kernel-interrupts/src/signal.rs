//! Lock-free bridge from interrupt handlers to async tasks.

use core::{
    future::Future,
    pin::Pin,
    sync::atomic::{AtomicBool, Ordering},
    task::{Context as TaskPollContext, Poll, Waker},
};

use futures_util::task::AtomicWaker;

use crate::context::Context;

/// A zero-allocation, lock-free signal that an interrupt handler can raise
/// and an async task can `.await`.
///
/// Multiple raises before the task polls are coalesced into a single wakeup.
pub struct IrqSignal {
    pending: AtomicBool,
    waker: AtomicWaker,
}

impl IrqSignal {
    /// Creates an unraised [`IrqSignal`].
    pub const fn new() -> Self {
        Self {
            pending: AtomicBool::new(false),
            waker: AtomicWaker::new(),
        }
    }

    /// Raises the signal and wakes any waiting task.
    ///
    /// Safe to call from interrupt context: it never allocates or spins.
    #[inline]
    pub fn raise(&self, _ctx: &impl Context) {
        self.pending.store(true, Ordering::Release);
        self.waker.wake();
    }

    pub(crate) fn record(&self) -> Option<Waker> {
        self.pending.store(true, Ordering::Release);
        self.waker.take()
    }

    /// Waits until the signal is raised, clearing the pending flag.
    ///
    /// Only one task may wait on a signal at a time; the signal has a single
    /// waker slot, so a later waiter would replace the earlier waiter's waker.
    pub fn wait(&self) -> Wait<'_> {
        Wait { signal: self }
    }

    /// Clears the registered waker, if any.
    pub fn clear_waker(&self) {
        self.waker.take();
    }

    /// Clears both any pending signal and any registered waker.
    pub fn reset(&self) {
        self.pending.store(false, Ordering::Release);
        self.waker.take();
    }
}

impl Default for IrqSignal {
    fn default() -> Self {
        Self::new()
    }
}

/// Future returned by [`IrqSignal::wait`].
pub struct Wait<'a> {
    signal: &'a IrqSignal,
}

impl Future for Wait<'_> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut TaskPollContext<'_>) -> Poll<()> {
        if self.signal.pending.swap(false, Ordering::AcqRel) {
            return Poll::Ready(());
        }
        self.signal.waker.register(cx.waker());
        // Check again in case an interrupt raised the signal between the first
        // swap and registering the waker.
        if self.signal.pending.swap(false, Ordering::AcqRel) {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }
}
