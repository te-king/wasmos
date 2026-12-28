//! PC 16550A transmit path. Each FIFO load is completed by one THRE interrupt.
#![no_std]
#![cfg(target_arch = "x86_64")]

use core::fmt::{self, Write};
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
        if self.read(offsets::LSR) & LSR::THR_EMPTY.bits() != 0 {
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

    pub fn emergency(&mut self, args: fmt::Arguments<'_>) {
        // A panic can precede driver startup. Select the data register.
        self.write(offsets::LCR, (LCR::WORD_LENGTH0 | LCR::WORD_LENGTH1).bits());
        self.stop();
        let mut status = Port::<u8>::new(self.0 + offsets::LSR as u16);
        let mut data = Port::<u8>::new(self.0);
        // SAFETY: exclusive port reservation, DLAB cleared above.
        let _ = unsafe { send(args, || status.read(), |byte| data.write(byte), 100_000) };
    }
}

// Share a single status-read budget across formatting fragments and the
// final drain. Even panic output must finish when the device stops responding.
struct Bounded<S, D> {
    status: S,
    data: D,
    remaining: usize,
}

impl<S: FnMut() -> u8, D> Bounded<S, D> {
    fn wait(&mut self, flag: LSR) -> fmt::Result {
        while self.remaining > 0 {
            self.remaining -= 1;
            if LSR::from_bits_retain((self.status)()).contains(flag) {
                return Ok(());
            }
            core::hint::spin_loop();
        }
        Err(fmt::Error)
    }
}

impl<S: FnMut() -> u8, D: FnMut(u8)> Write for Bounded<S, D> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        for byte in text.bytes() {
            self.wait(LSR::THR_EMPTY)?;
            (self.data)(byte);
        }
        Ok(())
    }
}

fn send(
    args: fmt::Arguments<'_>,
    status: impl FnMut() -> u8,
    data: impl FnMut(u8),
    remaining: usize,
) -> fmt::Result {
    let mut out = Bounded {
        status,
        data,
        remaining,
    };
    out.write_fmt(args)?;
    out.wait(LSR::TRANSMITTER_EMPTY)
}

#[test]
fn waits_for_each_byte_and_the_shift_register() {
    let mut states = [
        0,
        LSR::THR_EMPTY.bits(),
        LSR::DATA_READY.bits(),
        LSR::THR_EMPTY.bits(),
        LSR::THR_EMPTY.bits(),
        LSR::TRANSMITTER_EMPTY.bits(),
    ]
    .into_iter();
    let mut expected = "λ".bytes();
    send(
        format_args!("λ"),
        || states.next().unwrap(),
        |b| assert_eq!(expected.next(), Some(b)),
        6,
    )
    .unwrap();
    assert_eq!(states.next(), None);
    assert_eq!(expected.next(), None);
}

#[test]
fn stalled_writes_and_final_drain_share_the_budget() {
    for ready in [0, LSR::THR_EMPTY.bits()] {
        let mut polls = 0;
        let mut sent = 0;
        let result = send(
            format_args!("{}{}", 1, 2),
            || {
                polls += 1;
                ready
            },
            |_| sent += 1,
            4,
        );
        assert!(result.is_err());
        assert_eq!(polls, 4);
        assert_eq!(sent, if ready == 0 { 0 } else { 2 });
    }
}
