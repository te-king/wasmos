use core::fmt::{Arguments, Write};

use kernel_interrupts::IrqMutex;
use spin::Once;

use crate::arch::{self, Console};

/// The kernel log's port: installed once, then locked for each write.
static STDIO_PORT: Once<(IrqMutex<Console>, arch::EmergencyConsole)> = Once::new();

/// Installs `port` as the kernel log. Only the first port counts, and the
/// boot sequence only installs one (`exit` consumes its token).
pub fn install(port: Console, emergency: arch::EmergencyConsole) {
    STDIO_PORT.call_once(|| (IrqMutex::new(port), emergency));
}

#[doc(hidden)]
pub fn _log(args: Arguments) {
    if let Some((port, _)) = STDIO_PORT.get() {
        port.with(|port| write(port, args));
    }
}

/// Logs from the panic handler, even if the log lock is already held.
///
/// The holder may be this processor, interrupted mid-log by the panic, so
/// waiting for the lock could hang forever. If it's held, the message goes
/// out another way, perhaps in the middle of what the holder is writing.
#[cfg(not(test))]
pub fn log_panic(args: Arguments) {
    arch::disable_interrupts();
    if let Some((port, emergency)) = STDIO_PORT.get()
        && port.try_with(|port| write(port, args)).is_none()
    {
        let mut fallback = *emergency;
        write(&mut fallback, args);
    }
}

/// Writes to the log's port. Logging is best-effort: a failing `Display`
/// impl shouldn't panic.
fn write(port: &mut impl Write, args: Arguments) {
    let _ = port.write_fmt(args);
}

/// Logs a message to the kernel log.
#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => {
        $crate::log::_log(::core::format_args!($($arg)*))
    };
}

/// Logs a message to the kernel log, followed by a newline.
///
/// The message is formatted by its own `format_args!` rather than joined to
/// the newline with `concat!`, which would stop the format string capturing
/// variables (`logln!("{x}")`).
#[macro_export]
macro_rules! logln {
    ($($arg:tt)*) => {
        $crate::log!("{}\n", ::core::format_args!($($arg)*))
    };
}
