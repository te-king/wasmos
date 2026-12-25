//! Capability-based critical sections.

use core::marker::PhantomData;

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
