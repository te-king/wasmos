//! Capability-based critical sections and interrupt-safe cells.

use core::{
    cell::{Cell, UnsafeCell},
    marker::PhantomData,
};

use crate::arch;

/// Zero-sized proof that interrupts are currently disabled on this processor.
///
/// It is `!Send` and `!Sync` so it cannot be moved to another processor or
/// outlive the critical section that created it.
#[derive(Clone, Copy)]
pub struct CriticalSection<'cs> {
    _local: PhantomData<(&'cs (), *mut ())>,
}

impl<'cs> CriticalSection<'cs> {
    /// Creates a [`CriticalSection`] token.
    ///
    /// # Safety
    /// The caller must guarantee that interrupts are disabled on the current
    /// processor for the entire lifetime `'cs`.
    #[inline]
    pub const unsafe fn new() -> Self {
        Self {
            _local: PhantomData,
        }
    }
}

/// Runs `f` with interrupts disabled on the current processor, restoring the
/// previous interrupt state when `f` returns.
#[inline]
pub fn without_interrupts<R>(f: impl FnOnce(CriticalSection<'_>) -> R) -> R {
    struct Restore(bool);

    impl Drop for Restore {
        #[inline]
        fn drop(&mut self) {
            if self.0 {
                // SAFETY: The callback has returned, so its critical-section
                // token is no longer live.
                unsafe { arch::enable_interrupts() };
            }
        }
    }

    let was_enabled = arch::interrupts_enabled();
    if was_enabled {
        arch::disable_interrupts();
    }
    let _restore = Restore(was_enabled);

    // SAFETY: Interrupts were just disabled (or were already disabled) and
    // `_restore` keeps them disabled until after `f` returns.
    let cs = unsafe { CriticalSection::new() };
    f(cs)
}

/// Interior-mutable cell for data shared between normal code and interrupt
/// handlers on the *same* processor.
///
/// Mutable access requires a [`CriticalSection`] token, guaranteeing that no
/// interrupt handler on this processor can preempt the borrow, and a runtime
/// re-entrancy flag catches nested borrows within the same critical section.
pub struct IrqCell<T> {
    borrowed: Cell<bool>,
    value: UnsafeCell<T>,
}

impl<T> IrqCell<T> {
    /// Creates a new [`IrqCell`].
    pub const fn new(value: T) -> Self {
        Self {
            borrowed: Cell::new(false),
            value: UnsafeCell::new(value),
        }
    }

    /// Borrows the inner value mutably for the duration of `f`.
    ///
    /// # Panics
    /// Panics if the cell is already borrowed on this processor.
    #[inline]
    pub fn with<R>(&self, _cs: CriticalSection<'_>, f: impl FnOnce(&mut T) -> R) -> R {
        struct Release<'a>(&'a Cell<bool>);

        impl Drop for Release<'_> {
            #[inline]
            fn drop(&mut self) {
                self.0.set(false);
            }
        }

        assert!(
            !self.borrowed.replace(true),
            "IrqCell re-entrantly borrowed"
        );
        let _release = Release(&self.borrowed);

        // SAFETY: Interrupts are disabled (`_cs`), `IrqCell` is `!Sync`, and
        // `borrowed` ensures no active `&mut T` already exists on this CPU.
        f(unsafe { &mut *self.value.get() })
    }
}
