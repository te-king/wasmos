//! Transmit on a firmware-configured PL011. Only the owner may access MMIO.
#![no_std]

use arm_pl011_uart::{Interrupts, PL011Registers, UniqueMmioPointer};
use core::{
    fmt::{self, Write},
    ptr::NonNull,
};

pub struct Uart<'a>(arm_pl011_uart::Uart<'a>);

impl<'a> Uart<'a> {
    /// # Safety
    /// The caller transfers exclusive access to a live, aligned PL011
    /// register block mapped as device memory for the entire lifetime.
    pub unsafe fn reserve(base: NonNull<u8>) -> Self {
        // SAFETY: the caller provides an exclusive PL011 mapping.
        let regs = unsafe { UniqueMmioPointer::new(base.cast::<PL011Registers>()) };
        Self(arm_pl011_uart::Uart::new(regs))
    }

    pub fn prepare(&mut self) -> bool {
        self.stop();
        self.0.read_identification().is_valid()
    }

    /// A short write may never cross the TX interrupt threshold. Report
    /// accepted bytes immediately. Only a full FIFO needs a wakeup.
    pub fn queue(&mut self, bytes: &[u8]) -> usize {
        // Arm before priming. QEMU may complete the write immediately.
        self.0.set_interrupt_masks(Interrupts::TXI);
        let mut sent = 0;
        for &byte in bytes.iter().take(16) {
            if self.0.is_tx_fifo_full() {
                break;
            }
            self.0.write_word(byte);
            sent += 1;
        }
        sent
    }

    pub fn acknowledge(&mut self) -> bool {
        if !self.0.masked_interrupt_status().contains(Interrupts::TXI) {
            return false;
        }
        self.stop();
        true
    }

    pub fn stop(&mut self) {
        self.0.set_interrupt_masks(Interrupts::empty());
        self.0.clear_interrupts(Interrupts::TXI);
    }

    pub fn emergency(&mut self, args: fmt::Arguments<'_>) {
        self.stop();
        let _ = Bounded(&mut self.0, 100_000).write_fmt(args);
    }
}

struct Bounded<'a, 'b>(&'a mut arm_pl011_uart::Uart<'b>, usize);
impl Write for Bounded<'_, '_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for byte in s.bytes() {
            while self.0.is_tx_fifo_full() {
                self.1 = self.1.checked_sub(1).ok_or(fmt::Error)?;
                core::hint::spin_loop();
            }
            self.0.write_word(byte);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[repr(align(4096))]
    struct Bank([u32; 1024]);
    #[test]
    fn short_writes_succeed_without_a_threshold_interrupt() {
        let mut bank = Bank([0; 1024]);
        // SAFETY: exclusive aligned register storage for the test.
        let mut uart = unsafe { Uart::reserve(NonNull::from(&mut bank).cast()) };
        assert_eq!(uart.queue(b"x"), 1);
        assert!(!uart.acknowledge());
        assert_eq!(uart.queue(b"abc"), 3);
        assert!(!uart.acknowledge());
    }
    #[test]
    fn full_fifo_arms_tx_without_overwriting_data() {
        let mut bank = Bank([0; 1024]);
        bank.0[0x18 / 4] = 1 << 5;
        {
            // SAFETY: exclusive aligned register storage for the test.
            let mut uart = unsafe { Uart::reserve(NonNull::from(&mut bank).cast()) };
            assert_eq!(uart.queue(b"hello"), 0);
            assert!(!uart.acknowledge());
            assert!(Bounded(&mut uart.0, 3).write_str("!").is_err());
        }
        assert_eq!(bank.0[0], 0);
        assert_eq!(bank.0[0x38 / 4], 1 << 5);
    }

    #[test]
    fn tx_is_masked_and_cleared_before_eoi() {
        let mut bank = Bank([0; 1024]);
        bank.0[0x40 / 4] = 1 << 5;
        {
            // SAFETY: exclusive aligned register storage for the test.
            let mut uart = unsafe { Uart::reserve(NonNull::from(&mut bank).cast()) };
            assert_eq!(uart.queue(b"hello"), 5);
            assert!(uart.acknowledge());
        }
        assert_eq!(bank.0[0x38 / 4], 0);
        assert_eq!(bank.0[0x44 / 4], 1 << 5);
    }
}
