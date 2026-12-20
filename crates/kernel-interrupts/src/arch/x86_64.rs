use x86_64::instructions::interrupts;

/// Whether this processor's interrupts are enabled.
#[inline]
pub fn interrupts_enabled() -> bool {
    interrupts::are_enabled()
}

/// Enables this processor's interrupts.
#[inline]
///
/// # Safety
/// No [`CriticalSection`](crate::CriticalSection) token may be live on this
/// processor.
pub unsafe fn enable_interrupts() {
    interrupts::enable();
}

/// Disables this processor's interrupts.
#[inline]
pub fn disable_interrupts() {
    interrupts::disable();
}

/// Halts until the next interrupt, unless `ready()` returns true.
///
/// `ready` runs with interrupts disabled, and `enable_and_hlt` re-enables
/// them atomically with the halt, so an interrupt that would make it true
/// can't slip in between the check and the halt. Interrupts are enabled when
/// this returns.
#[inline]
///
/// # Safety
/// No critical-section token may be live, and `context` must represent the
/// current non-interrupt execution context.
pub unsafe fn wait_for_interrupt(_context: &crate::TaskContext, ready: impl FnOnce() -> bool) {
    interrupts::disable();
    if ready() {
        // SAFETY: The caller guarantees that no critical-section token is live.
        unsafe { enable_interrupts() };
    } else {
        interrupts::enable_and_hlt();
    }
}
