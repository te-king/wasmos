//! PC 16550A transmit path. Each FIFO load is completed by one THRE interrupt.
#![no_std]
#![cfg(target_arch = "x86_64")]

use uart_16550::spec::{
    FIFO_SIZE,
    registers::{FCR, IER, LCR, LSR, MCR, offsets},
};
use x86_64::instructions::port::Port;

pub const COM1: u16 = 0x3f8;

pub struct Uart(u16);

impl Uart {
    /// # Safety
    /// The caller transfers exclusive access to all eight registers of
    /// this PC port. The reservation must remain valid for the kernel lifetime.
    pub unsafe fn reserve(base: u16) -> Self {
        assert!(matches!(base, COM1 | 0x2f8));
        Self(base)
    }

    fn read(&mut self, offset: usize) -> u8 {
        // SAFETY: private offsets within the reserved register block.
        unsafe { Port::new(self.0 + offset as u16).read() }
    }
    fn write(&mut self, offset: usize, value: u8) {
        // SAFETY: private offsets within the reserved register block.
        unsafe { Port::new(self.0 + offset as u16).write(value) }
    }

    /// 115200 8N1. Avoid the blocking drain in uart_16550::init.
    pub fn prepare(&mut self) -> bool {
        if self.read(offsets::LSR) == 0xff {
            return false;
        }
        let format = (LCR::WORD_LENGTH0 | LCR::WORD_LENGTH1).bits();
        self.write(offsets::LCR, format);
        self.stop();
        self.write(offsets::LCR, LCR::DLAB.bits());
        self.write(offsets::DLL, 1);
        self.write(offsets::DLM, 0);
        self.write(offsets::LCR, format);
        self.write(
            offsets::MCR,
            (MCR::DTR | MCR::RTS | MCR::OUT_2_INT_ENABLE).bits(),
        );
        self.write(offsets::FCR, FCR::FIFO_ENABLE.bits());
        // Both FIFO status bits must be set before using a 16-byte burst.
        self.read(offsets::ISR) & 0xc0 == 0xc0
    }

    pub fn queue(&mut self, bytes: &[u8]) -> usize {
        // The handler clears THRE in IER when it acknowledges the previous
        // burst. Until then leave the FIFO alone even on a fast emulator.
        if self.read(offsets::IER) & IER::THR_EMPTY.bits() != 0 {
            return 0;
        }
        let mut sent = 0;
        if self.tx_ready() {
            for &byte in bytes.iter().take(FIFO_SIZE) {
                self.write(offsets::DATA, byte);
                sent += 1;
            }
        }
        // Enabling THRE also interrupts if the FIFO already drained.
        self.write(offsets::IER, IER::THR_EMPTY.bits());
        sent
    }

    pub fn acknowledge(&mut self) -> bool {
        if self.read(offsets::ISR) & 0x0f != 0x02 {
            return false;
        }
        self.stop();
        true
    }

    pub fn stop(&mut self) {
        self.write(offsets::IER, 0)
    }

    /// THRE alone says nothing about the last byte in the shift register.
    pub fn drained(&mut self) -> bool {
        self.read(offsets::LSR) & LSR::TRANSMITTER_EMPTY.bits() != 0
    }

    pub fn begin_emergency(&mut self) {
        // A panic can precede driver startup. Select the data register.
        self.write(offsets::LCR, (LCR::WORD_LENGTH0 | LCR::WORD_LENGTH1).bits());
        self.stop();
    }

    fn tx_ready(&mut self) -> bool {
        self.read(offsets::LSR) & LSR::THR_EMPTY.bits() != 0
    }

    pub fn try_send(&mut self, byte: u8) -> bool {
        if !self.tx_ready() {
            return false;
        }
        self.write(offsets::DATA, byte);
        true
    }
}
