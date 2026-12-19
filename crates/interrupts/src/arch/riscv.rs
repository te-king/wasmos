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
pub fn enable_interrupts() {
    // SAFETY: Setting `sstatus.SIE` enables supervisor interrupts on this hart.
    unsafe { asm!("csrsi sstatus, 2", options(nomem, nostack, preserves_flags)) };
}

/// Disables supervisor interrupts (`sstatus.SIE`) on this hart.
#[inline]
pub fn disable_interrupts() {
    // SAFETY: Clearing `sstatus.SIE` masks supervisor interrupts on this hart.
    unsafe { asm!("csrci sstatus, 2", options(nomem, nostack, preserves_flags)) };
}

/// Halts until the next interrupt, unless `ready()` returns true.
///
/// On RISC-V `wfi` wakes on pending enabled interrupts even when `sstatus.SIE`
/// is clear, so checking `ready()` with SIE masked avoids missed wakeups.
#[inline]
pub fn wait_for_interrupt(ready: impl FnOnce() -> bool) {
    disable_interrupts();
    if !ready() {
        // SAFETY: WFI hints the hart to stall until an interrupt arrives.
        unsafe { asm!("wfi", options(nomem, nostack, preserves_flags)) };
    }
    enable_interrupts();
}
