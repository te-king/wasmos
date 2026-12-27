//! Serial output on a PL011 configured by the firmware.
#![no_std]

use arm_pl011_uart::{PL011Registers, Uart, UniqueMmioPointer};
use core::{fmt, ptr::NonNull};

pub type Console = Uart<'static>;

// The PL011 driver owns its registers exclusively. If a panic occurs
// inside a log write, skip the diagnostic instead of aliasing the port.
#[derive(Clone, Copy)]
pub struct EmergencyConsole;

impl fmt::Write for EmergencyConsole {
    fn write_str(&mut self, _: &str) -> fmt::Result {
        Err(fmt::Error)
    }
}

/// Take over a PL011 without changing baud rate or line settings.
///
/// # Safety
/// `base` must point to an aligned, enabled PL011 register block, mapped
/// as device memory for the life of the kernel. The caller transfers
/// exclusive use of that block to the returned console.
pub unsafe fn open(base: NonNull<u8>) -> (Console, EmergencyConsole) {
    // SAFETY: The caller guarantees a permanent and exclusive PL011 mapping.
    let regs = unsafe { UniqueMmioPointer::new(base.cast::<PL011Registers>()) };
    (Uart::new(regs), EmergencyConsole)
}

#[test]
fn panic_fallback_never_touches_the_busy_uart() {
    use core::fmt::Write;
    assert!(EmergencyConsole.write_str("panic").is_err());
}
