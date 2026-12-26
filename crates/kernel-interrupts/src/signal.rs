//! Lock-free bridge from interrupt handlers to async tasks.

use core::{
    future::poll_fn,
    sync::atomic::{AtomicBool, Ordering},
    task::Poll,
};

use atomic_waker::AtomicWaker;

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
    /// The signal itself never allocates or spins. A waiter must supply
    /// a waker that is safe to run in interrupt context.
    #[inline]
    pub fn raise(&self, _ctx: &impl Context) {
        self.pending.store(true, Ordering::Release);
        self.waker.wake();
    }

    /// Waits until the signal is raised, clearing the pending flag.
    ///
    /// Only one task may wait on a signal at a time; the signal has a single
    /// waker slot, so a later waiter would replace the earlier waiter's waker.
    pub fn wait(&self) -> impl Future<Output = ()> + '_ {
        poll_fn(|cx| {
            if self.pending.swap(false, Ordering::AcqRel) {
                return Poll::Ready(());
            }
            self.waker.register(cx.waker());
            // An interrupt can arrive after the first check and before
            // the task's waker is registered.
            if self.pending.swap(false, Ordering::AcqRel) {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
    }

    /// Clears the registered waker, if any.
    pub fn clear_waker(&self) {
        self.waker.take();
    }
}

impl Default for IrqSignal {
    fn default() -> Self {
        Self::new()
    }
}
