#![cfg_attr(target_arch = "x86_64", feature(abi_x86_interrupt))]
#![cfg_attr(not(test), no_main)]
#![no_std]

extern crate alloc;

use thiserror::Error;

mod arch;
mod boot;
mod console;
mod drivers;
mod logging;
mod memory;
mod platform;
mod run;
mod smoke;
mod work;

use arch::CpuId;
use kernel_time::Timer;
use smoke::run as kernel_main;

/// Why the kernel proper failed.
#[derive(Debug, Error)]
pub enum Error {
    /// A guest failed, trapping or failing to load.
    #[error("cpu {cpu}: guest: {error}")]
    Guest {
        cpu: CpuId,
        error: kernel_wasm::Error,
    },
    #[error("cpu {cpu}: guest job cancelled")]
    Cancelled { cpu: CpuId },
    // Each driver's error was already logged as it happened.
    #[error("PCI driver startup failed: {0}")]
    Driver(#[source] drivers::Error),
    #[error("PCI device failed: {0}")]
    Service(#[source] drivers::Error),
}

/// Poll the console as soon as the clock is available, alongside AP
/// startup. A large processor inventory can otherwise wrap before replay.
async fn run_bsp<T>(clock: kernel_time::Clock, start: impl AsyncFnOnce(&'static Timer) -> T) -> T {
    clock
        .serve(async move |timer| console::run(timer, start(timer)).await)
        .await
}
