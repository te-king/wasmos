//! Allocation-free 16550 serial console with a panic fallback.
#![no_std]
#![cfg(target_arch = "x86_64")]

use core::fmt;
use uart_16550::{
    Config, Uart16550Tty, Uart16550TtyError,
    backend::{PioBackend, PortIoAddress},
    spec::registers::{LSR, offsets},
};
use x86_64::instructions::port::Port;

pub const COM1: u16 = 0x3f8;

/// Formatted terminal output. Use `inner_mut()` for raw embedded-io reads and writes.
pub type Console = Uart16550Tty<PioBackend>;

/// Initializes and tests the UART, returning two writers for the same port.
///
/// # Safety
/// The caller must have I/O privileges and exclusive use of all eight UART
/// registers for the lifetime of both writers. Keep the UART configured
/// for data access while the emergency writer can run.
pub unsafe fn open(
    base: u16,
) -> Result<(Console, EmergencyConsole), Uart16550TtyError<PortIoAddress>> {
    // SAFETY: The caller owns the full port range.
    let tty = unsafe { Console::new_port(base, Config::default()) }?;
    Ok((tty, EmergencyConsole(base)))
}

/// Last-resort output when a panic interrupts the normal writer. This holds
/// no references to the locked TTY. Output from different CPUs may interleave.
#[derive(Clone, Copy)]
pub struct EmergencyConsole(u16);

impl fmt::Write for EmergencyConsole {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let mut status = Port::<u8>::new(self.0 + offsets::LSR as u16);
        let mut data = Port::<u8>::new(self.0);
        // SAFETY: Only open constructs this writer, after initializing the UART.
        unsafe { send(text, || status.read(), |byte| data.write(byte)) }
        Ok(())
    }
}

/// Always use the bounded writer, including when the TTY is idle.
pub fn panic_write(_: &mut Console, mut out: EmergencyConsole, args: fmt::Arguments<'_>) {
    use fmt::Write;
    let _ = out.write_fmt(args);
}

const ATTEMPTS: usize = 100_000;

fn send(text: &str, mut status: impl FnMut() -> u8, mut write: impl FnMut(u8)) {
    for byte in text.bytes() {
        // A stuck UART must not prevent the panic handler from terminating.
        let _ = (0..ATTEMPTS).any(|_| LSR::from_bits_retain(status()).contains(LSR::THR_EMPTY));
        write(byte);
    }
}

#[test]
fn waits_for_ready_for_each_byte() {
    let mut states = [
        0,
        LSR::THR_EMPTY.bits(),
        LSR::DATA_READY.bits(),
        LSR::THR_EMPTY.bits(),
    ]
    .into_iter();
    let mut expected = "λ".bytes();
    send(
        "λ",
        || states.next().unwrap(),
        |b| assert_eq!(expected.next(), Some(b)),
    );
    assert_eq!(states.next(), None);
    assert_eq!(expected.next(), None);
}

#[test]
fn stuck_port_still_attempts_output() {
    let mut polls = 0;
    let mut sent = None;
    send(
        "!",
        || {
            polls += 1;
            0
        },
        |b| sent = Some(b),
    );
    assert_eq!(polls, ATTEMPTS);
    assert_eq!(sent, Some(b'!'));
}
