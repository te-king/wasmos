use core::arch::asm;

const SSTATUS_SIE: usize = 1 << 1;

/// Whether supervisor interrupts (`sstatus.SIE`) are enabled on this hart.
#[inline]
pub fn interrupts_enabled() -> bool {
    let sstatus: usize;
    // SAFETY: Reading `sstatus` has no side effects in S-mode.
    unsafe {
        asm!("csrr {0}, sstatus", out(reg) sstatus, options(nomem, nostack, preserves_flags))
    };
    (sstatus & SSTATUS_SIE) != 0
}

/// Enables supervisor interrupts (`sstatus.SIE`) on this hart.
#[inline]
///
/// # Safety
/// No [`CriticalSection`](crate::CriticalSection) token may be live on this
/// hart.
pub unsafe fn enable_interrupts() {
    // SAFETY: Setting `sstatus.SIE` enables supervisor interrupts on this hart.
    unsafe { asm!("csrsi sstatus, 2", options(nostack, preserves_flags)) };
}

/// Disables supervisor interrupts (`sstatus.SIE`) on this hart.
#[inline]
pub fn disable_interrupts() {
    // SAFETY: Clearing `sstatus.SIE` masks supervisor interrupts on this hart.
    unsafe { asm!("csrci sstatus, 2", options(nostack, preserves_flags)) };
}

/// Halts until the next interrupt, unless `ready()` returns true.
///
/// On RISC-V `wfi` wakes on pending enabled interrupts even when `sstatus.SIE`
/// is clear, so checking `ready()` with SIE masked avoids missed wakeups.
#[inline]
///
/// # Safety
/// No critical-section token may be live, and `context` must represent the
/// current non-interrupt execution context.
pub unsafe fn wait_for_interrupt(_context: &crate::TaskContext, ready: impl FnOnce() -> bool) {
    disable_interrupts();
    if !ready() {
        // SAFETY: WFI hints the hart to stall until an interrupt arrives.
        unsafe { asm!("wfi", options(nomem, nostack, preserves_flags)) };
    }
    // SAFETY: The caller guarantees that no critical-section token is live.
    unsafe { enable_interrupts() };
}
