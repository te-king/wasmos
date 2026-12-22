//! Host-side stand-ins for privileged interrupt instructions.

pub fn interrupts_enabled() -> bool {
    false
}

pub fn disable_interrupts() {}

/// # Safety
/// The caller must not hold a critical-section token.
pub unsafe fn enable_interrupts() {}

/// # Safety
/// The caller must not hold a critical-section token.
pub unsafe fn wait_for_interrupt(_: &crate::TaskContext, ready: impl FnOnce() -> bool) {
    assert!(ready());
}
