use core::fmt;

use x86_64::instructions::port::Port;

use super::boot::COM1;

/// The log's serial port, for a panic while something holds the log's lock.
/// It has no state of its own, so it can't conflict with the holder in
/// memory: at worst their output is mixed.
pub struct EmergencyConsole;

impl fmt::Write for EmergencyConsole {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        text.bytes().for_each(send);
        Ok(())
    }
}

/// Sends one byte, once the port is ready or has had long enough.
fn send(byte: u8) {
    const LINE_STATUS: u16 = COM1 + 5;
    const READY: u8 = 1 << 5;
    const ATTEMPTS: usize = 100_000;

    // SAFETY: These are the serial port's own registers, set up before the
    // log was installed. Accessing them has no effect on memory.
    unsafe {
        let mut status = Port::<u8>::new(LINE_STATUS);
        let _ = (0..ATTEMPTS).any(|_| status.read() & READY != 0);
        Port::new(COM1).write(byte);
    }
}
