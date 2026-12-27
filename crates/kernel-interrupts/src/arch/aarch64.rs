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
///
/// # Safety
/// The processor must be ready to handle interrupts and outside any
/// section that relies on local interrupts staying masked.
#[inline]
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
