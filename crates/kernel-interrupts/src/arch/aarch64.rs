use core::arch::asm;

const DAIF_IRQ_MASK: u64 = 1 << 7;

/// Whether this processor's IRQ interrupts are enabled.
#[inline]
pub fn interrupts_enabled() -> bool {
    let daif: u64;
    // SAFETY: Reading DAIF has no side effects in EL1+.
    unsafe { asm!("mrs {0}, daif", out(reg) daif, options(nomem, nostack, preserves_flags)) };
    (daif & DAIF_IRQ_MASK) == 0
}

/// Enables this processor's IRQ interrupts.
#[inline]
///
/// # Safety
/// No [`CriticalSection`](crate::CriticalSection) token may be live on this
/// processor.
pub unsafe fn enable_interrupts() {
    // SAFETY: Clearing the DAIF.I bit enables IRQs on the current processor.
    unsafe { asm!("msr daifclr, #2", options(nostack, preserves_flags)) };
}

/// Disables this processor's IRQ interrupts.
#[inline]
pub fn disable_interrupts() {
    // SAFETY: Setting the DAIF.I bit masks IRQs on the current processor.
    unsafe { asm!("msr daifset, #2", options(nostack, preserves_flags)) };
}

/// Halts until the next interrupt, unless `ready()` returns true.
///
/// On AArch64 `wfi` wakes even when `DAIF.I` is set, so checking `ready()`
/// with IRQs masked avoids missed wakeups before `wfi`, and IRQs are
/// re-enabled immediately after.
#[inline]
///
/// # Safety
/// No critical-section token may be live, and `context` must represent the
/// current non-interrupt execution context.
pub unsafe fn wait_for_interrupt(_context: &crate::TaskContext, ready: impl FnOnce() -> bool) {
    disable_interrupts();
    if !ready() {
        // SAFETY: WFI suspends execution until an interrupt is pending.
        unsafe { asm!("wfi", options(nomem, nostack, preserves_flags)) };
    }
    // SAFETY: The caller guarantees that no critical-section token is live.
    unsafe { enable_interrupts() };
}
