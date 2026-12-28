use crate::arch;
use ::log::{Level, LevelFilter, Log, Metadata};
use core::{
    fmt::Arguments,
    sync::atomic::{AtomicBool, Ordering},
};
use kernel_log::{History, Record, SLOTS};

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

#[doc(hidden)]
pub fn _log(level: Level, target: &str, args: Arguments) {
    let mut record = Record::new(level, target, args);
    let ticks = kernel_time::now();
    record.ticks = (ticks != 0).then_some(ticks);
    record.cpu = Some(arch::hardware_id());
    HISTORY.append(record);
    crate::console::notify();
}

/// At most one CPU can start a terminal record. A concurrent panic must
/// never append a second verdict or wait on the interrupted writer.
static TERMINAL: AtomicBool = AtomicBool::new(false);

pub fn terminal(args: Arguments) {
    if !TERMINAL.swap(true, Ordering::Relaxed) {
        crate::console::emergency(args);
    }
}

/// Never wait for a lock held by interrupted code.
#[cfg(not(test))]
pub fn log_panic(args: Arguments) {
    arch::disable_interrupts();
    terminal(args);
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
