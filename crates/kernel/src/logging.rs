use crate::arch;
use core::{
    fmt::Arguments,
    sync::atomic::{AtomicBool, Ordering},
};
use kernel_log::{History, Record, SLOTS};
use log::{Level, LevelFilter, Log, Metadata};

pub(super) static HISTORY: History<SLOTS> = History::new();

struct Logger;

impl Log for Logger {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        true
    }
    fn log(&self, entry: &log::Record<'_>) {
        append(
            entry.level(),
            entry.target(),
            format_args!("{}\n", entry.args()),
        );
    }
    fn flush(&self) {}
}

pub fn init() {
    log::set_logger(&Logger).expect("one kernel logger");
    log::set_max_level(LevelFilter::Info);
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

/// Shell writes may form separate fragments of a line.
pub(super) fn guest(text: &str) {
    append(
        Level::Info,
        "guest",
        format_args!("{}", wasmos_abi::boot::GuestText(text)),
    );
}

fn append(level: Level, target: &str, args: Arguments) {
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

fn terminal(args: Arguments) {
    if !TERMINAL.swap(true, Ordering::Relaxed) {
        crate::console::emergency(args);
    }
}

/// Report only after the console has drained. No normal writer or replay
/// may follow the terminal record.
pub(crate) fn finish(result: Result<crate::run::Completed, impl core::fmt::Display>) -> ! {
    arch::disable_interrupts();
    match result {
        Ok(completed) => {
            let result = wasmos_abi::boot::Success {
                ready: &completed.ready,
                remote: completed.remote,
            };
            // The last guest print need not have ended with a newline.
            terminal(format_args!("\n{result}\n"));
            arch::succeed()
        }
        Err(err) => fail(format_args!("kernel: {err}")),
    }
}

fn fail(message: Arguments) -> ! {
    terminal(format_args!("\n{message}\n{}\n", wasmos_abi::boot::FAILED));
    arch::fail()
}

#[cfg(not(test))]
#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    arch::disable_interrupts();
    fail(format_args!("Kernel panic: {info}"))
}
