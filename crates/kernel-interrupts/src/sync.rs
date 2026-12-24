//! Locks for data that interrupt handlers can reach too.
//!
//! An interrupt handler that takes a lock its own processor already holds
//! would spin forever, so an [`IrqMutex`] holds off this processor's
//! interrupts for as long as it's held. Other processors' interrupts carry
//! on, and their handlers just wait their turn.

use core::{
    cell::UnsafeCell,
    hint,
    sync::atomic::{AtomicBool, Ordering},
};

use crate::critical::without_interrupts;

/// A spin lock that disables this processor's interrupts while it's held,
/// and restores them once it's released.
///
/// The data is only reachable inside a closure, rather than through a guard.
/// A guard could be dropped after one taken later, or inside a critical
/// section that began after it, and would turn interrupts back on under
/// either. Closures can only end in the reverse order they began.
#[derive(Default)]
pub struct IrqMutex<T> {
    locked: AtomicBool,
    value: UnsafeCell<T>,
}

// SAFETY: `locked` lets one processor at a time reach the value, so sharing
// the lock only ever moves access to it between processors.
unsafe impl<T: Send> Sync for IrqMutex<T> {}

impl<T> IrqMutex<T> {
    /// Creates an unlocked mutex holding `value`.
    pub const fn new(value: T) -> Self {
        IrqMutex {
            locked: AtomicBool::new(false),
            value: UnsafeCell::new(value),
        }
    }

    /// Runs `f` with the value, once no one else has it.
    ///
    /// `f` must not lock the same mutex again: it would wait for itself
    /// forever.
    pub fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        without_interrupts(|_| {
            while !self.acquire() {
                hint::spin_loop();
            }
            let _unlock = Unlock(&self.locked);
            // SAFETY: `acquire` succeeded, so nothing else has the value
            // until `_unlock` is dropped, after `f` has returned.
            f(unsafe { &mut *self.value.get() })
        })
    }

    /// Runs `f` with the value, even if something else has it.
    ///
    /// # Safety
    /// If the mutex is held, its holder must never touch the value again, or
    /// `f` must tolerate it doing so.
    pub unsafe fn seize<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        without_interrupts(|_| {
            let _unlock = self.acquire().then(|| Unlock(&self.locked));
            // SAFETY: Either `acquire` succeeded, or the caller vouches for
            // the holder.
            f(unsafe { &mut *self.value.get() })
        })
    }

    fn acquire(&self) -> bool {
        self.locked
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
    }
}

/// Releases a mutex when dropped.
struct Unlock<'a>(&'a AtomicBool);

impl Drop for Unlock<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}
