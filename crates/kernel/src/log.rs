use ::log::{Level, LevelFilter, Log, Metadata};
use core::fmt::Arguments;
#[cfg(target_arch = "aarch64")]
use core::fmt::Write;
use kernel_log::{History, Record, SLOTS};

#[cfg(target_arch = "aarch64")]
use kernel_interrupts::IrqMutex;
#[cfg(target_arch = "aarch64")]
use spin::Once;

use crate::arch;
#[cfg(target_arch = "aarch64")]
use crate::arch::Console;

pub(super) static HISTORY: History<SLOTS> = History::new();

struct Logger;

impl Log for Logger {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        true
    }
    fn log(&self, entry: &::log::Record<'_>) {
        _log(
            entry.level(),
            entry.target(),
            format_args!("{}\n", entry.args()),
        );
    }
    fn flush(&self) {}
}

pub fn init() {
    ::log::set_logger(&Logger).expect("one kernel logger");
    ::log::set_max_level(LevelFilter::Info);
}

/// Borrow firmware only during this synchronous replay. Never register a
/// global UEFI logger or keep stdout across the final memory map.
pub fn firmware(_boot: &crate::boot::BootServices) {
    // SAFETY: the boot token guarantees a live table. A headless firmware
    // may omit stdout, in which case with_stdout would panic.
    if uefi::table::system_table_raw()
        .is_some_and(|table| unsafe { !table.as_ref().stdout.is_null() })
    {
        uefi::system::with_stdout(|out| {
            let _ = HISTORY.replay(out);
        });
    }
}

/// The kernel log's port: installed once, then locked for each write.
#[cfg(target_arch = "aarch64")]
static STDIO_PORT: Once<(IrqMutex<Console>, arch::EmergencyConsole)> = Once::new();

/// Installs `port` as the kernel log. Only the first port counts, and the
/// boot sequence only installs one (`exit` consumes its token).
#[cfg(target_arch = "aarch64")]
pub fn install(port: Console, emergency: arch::EmergencyConsole) {
    STDIO_PORT.call_once(|| {
        let mut port = port;
        let _ = HISTORY.replay(&mut port);
        (IrqMutex::new(port), emergency)
    });
}

#[doc(hidden)]
pub fn _log(level: Level, target: &str, args: Arguments) {
    let mut record = Record::new(level, target, args);
    let ticks = kernel_time::now();
    record.ticks = (ticks != 0).then_some(ticks);
    record.cpu = Some(arch::hardware_id());
    #[cfg(target_arch = "aarch64")]
    terminal(format_args!("{record}"));
    HISTORY.append(record);
    #[cfg(target_arch = "x86_64")]
    crate::console::notify();
}

/// Boot framing must never be truncated or replayed from history.
pub fn terminal(args: Arguments) {
    #[cfg(target_arch = "x86_64")]
    crate::console::emergency(args);
    #[cfg(target_arch = "aarch64")]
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
    #[cfg(target_arch = "x86_64")]
    crate::console::emergency(args);
    #[cfg(target_arch = "aarch64")]
    if let Some((port, emergency)) = STDIO_PORT.get()
        && port
            .try_with(|port| arch::panic_write(port, *emergency, args))
            .is_none()
    {
        let mut fallback = *emergency;
        write(&mut fallback, args);
    }
}

/// Writes to the log's port. Logging is best-effort: a failing `Display`
/// impl shouldn't panic.
#[cfg(target_arch = "aarch64")]
fn write(port: &mut impl Write, args: Arguments) {
    let _ = port.write_fmt(args);
}

/// Logs a message to the kernel log.
#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => {
        $crate::log::_log(::log::Level::Info, module_path!(), ::core::format_args!($($arg)*))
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
