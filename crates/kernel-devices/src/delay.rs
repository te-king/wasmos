//! Minimal async delay trait for device drivers.
//!
//! Decouples drivers from the kernel's concrete timer implementation while
//! allowing generic async driver routines to produce `Send` futures.

use core::future::Future;

/// Async timer capability measured in kernel ticks.
pub trait Delay {
    /// Future returned by [`sleep`](Self::sleep).
    type Sleep<'a>: Future<Output = ()> + Send + 'a
    where
        Self: 'a;

    /// Waits for at least `ticks` full timer periods.
    fn sleep(&self, ticks: u64) -> Self::Sleep<'_>;

    /// Polls `done` once per tick until it returns `true` or `ticks` periods
    /// have elapsed.
    fn within(
        &self,
        ticks: u64,
        done: impl Fn() -> bool + Send,
    ) -> impl Future<Output = bool> + Send
    where
        Self: Sync;
}
