//! Owned device interrupt line handle.

use core::fmt::Debug;

use crate::signal::{IrqSignal, Wait};

/// Exclusive ownership of a single allocated interrupt line.
///
/// Unlike a bare [`IrqSignal`], `IrqLine` is non-`Copy` and requires `&mut self`
/// to [`wait`](Self::wait), enforcing at compile time that at most one task
/// awaits the line at a time. Dropping the handle clears any registered waker
/// and invokes its release callback to retire or safely reclaim the line.
pub struct IrqLine<L: Copy + Eq + Debug> {
    line: L,
    signal: &'static IrqSignal,
    release: fn(L, &'static IrqSignal),
}

impl<L: Copy + Eq + Debug> IrqLine<L> {
    /// Constructs an owned handle for an allocated interrupt line.
    ///
    /// # Safety
    /// `line` must be exclusively owned by this handle until `release` is
    /// called on drop, and `signal` must be the [`IrqSignal`] raised by its
    /// handler. Before making a line reusable, `release` must stop its source,
    /// drain all pending and in-progress deliveries, and reset `signal`, in
    /// that order. Otherwise it must permanently retire the line and clear
    /// the registered waker.
    pub const unsafe fn new(
        line: L,
        signal: &'static IrqSignal,
        release: fn(L, &'static IrqSignal),
    ) -> Self {
        Self {
            line,
            signal,
            release,
        }
    }

    /// Returns the underlying interrupt line or vector identifier.
    #[inline]
    pub const fn line(&self) -> L {
        self.line
    }

    /// Waits until this interrupt line fires.
    ///
    /// Taking `&mut self` guarantees at compile time that only one task awaits
    /// this line's single waker slot.
    #[inline]
    pub fn wait(&mut self) -> Wait<'_> {
        self.signal.wait()
    }
}

impl<L: Copy + Eq + Debug> Drop for IrqLine<L> {
    fn drop(&mut self) {
        (self.release)(self.line, self.signal);
    }
}
