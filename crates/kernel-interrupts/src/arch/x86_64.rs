pub use x86_64::instructions::interrupts::{
    are_enabled as interrupts_enabled, disable as disable_interrupts,
};

/// Enables this processor's interrupts.
///
/// # Safety
/// The processor must be ready to handle interrupts and outside any
/// section that relies on local interrupts staying masked.
#[inline]
pub unsafe fn enable_interrupts() {
    x86_64::instructions::interrupts::enable();
}
