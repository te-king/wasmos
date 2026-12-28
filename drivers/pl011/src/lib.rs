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

    /// The FIFO can be empty while the shift register is still busy.
    pub fn drained(&mut self) -> bool {
        self.0.is_tx_fifo_empty() && !self.0.is_busy()
    }

    pub fn emergency(&mut self, args: fmt::Arguments<'_>) {
        self.stop();
        let _ = Bounded::new(self, 100_000).send(args);
    }
}

struct Bounded<'a, 'b> {
    uart: &'a mut Uart<'b>,
    remaining: usize,
}

impl<'a, 'b> Bounded<'a, 'b> {
    fn new(uart: &'a mut Uart<'b>, remaining: usize) -> Self {
        Self { uart, remaining }
    }

    fn wait(&mut self, mut ready: impl FnMut(&mut Uart<'_>) -> bool) -> fmt::Result {
        while self.remaining > 0 {
            self.remaining -= 1;
            if ready(self.uart) {
                return Ok(());
            }
            core::hint::spin_loop();
        }
        Err(fmt::Error)
    }
    fn send(mut self, args: fmt::Arguments<'_>) -> fmt::Result {
        self.write_fmt(args)?;
        self.wait(|uart| uart.drained())
    }
}

impl Write for Bounded<'_, '_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for byte in s.bytes() {
            self.wait(|uart| !uart.0.is_tx_fifo_full())?;
            self.uart.0.write_word(byte);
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
            assert!(Bounded::new(&mut uart, 3).send(format_args!("!")).is_err());
        }
        assert_eq!(bank.0[0], 0);
        assert_eq!(bank.0[0x38 / 4], 1 << 5);
    }

    #[test]
    fn drain_requires_empty_fifo_and_idle_transmitter() {
        const EMPTY: u32 = 1 << 7;
        const BUSY: u32 = 1 << 3;
        for flags in [0, BUSY, EMPTY | BUSY, EMPTY] {
            let mut bank = Bank([0; 1024]);
            bank.0[0x18 / 4] = flags;
            // SAFETY: exclusive aligned register storage for the test.
            let mut uart = unsafe { Uart::reserve(NonNull::from(&mut bank).cast()) };
            assert_eq!(uart.drained(), flags == EMPTY);
            assert!(Bounded::new(&mut uart, 1).send(format_args!("!")).is_err());
            assert_eq!(
                Bounded::new(&mut uart, 2).send(format_args!("!")).is_ok(),
                flags == EMPTY
            );
        }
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
