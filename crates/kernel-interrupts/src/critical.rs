//! Local interrupt masking.

#[cfg(not(test))]
use crate::arch;
#[cfg(test)]
use tests::arch;

/// Run `f` with local interrupts masked. Only the outermost call that
/// masked interrupts restores them, on return or unwinding.
#[inline]
pub fn without_interrupts<R>(f: impl FnOnce() -> R) -> R {
    if !arch::interrupts_enabled() {
        return f();
    }
    arch::disable_interrupts();
    // SAFETY: This call masked interrupts and the callback has exited.
    scopeguard::defer! { unsafe { arch::enable_interrupts() } }
    f()
}

#[cfg(test)]
mod tests;
