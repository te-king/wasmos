//! Locks for data that interrupt handlers can reach too.
//!
//! An interrupt handler that takes a lock its own processor already holds
//! would spin forever, so an [`IrqMutex`] holds off this processor's
//! interrupts for as long as it's held. Other processors' interrupts carry
//! on, and their handlers just wait their turn.

use embassy_sync::blocking_mutex::Mutex;
use maitake_sync::spin::Spinlock;

use crate::critical::without_interrupts;

/// A spin lock that disables this processor's interrupts while it's held,
/// and restores them once it's released.
///
/// Keeping the guard inside the closure ensures the lock is released
/// before interrupts are restored, including when sections are nested.
/// Each mutex uses its own spinlock so it also works during early boot,
/// before the global critical-section implementation is available.
pub struct IrqMutex<T>(Mutex<Spinlock, T>);

impl<T: Default> Default for IrqMutex<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T> IrqMutex<T> {
    /// Creates an unlocked mutex holding `value`.
    pub const fn new(value: T) -> Self {
        Self(Mutex::new(value))
    }

    /// Runs `f` with exclusive access to the value.
    ///
    /// Locking the same mutex again inside `f` would deadlock.
    pub fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        without_interrupts(|_| self.0.lock(f))
    }

    /// Runs `f` with the value, or returns `None` if something has it.
    pub fn try_with<R>(&self, f: impl FnOnce(&mut T) -> R) -> Option<R> {
        without_interrupts(|_| self.0.try_lock(f))
    }
}
