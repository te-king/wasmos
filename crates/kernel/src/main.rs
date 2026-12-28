#![cfg_attr(target_arch = "x86_64", feature(abi_x86_interrupt))]
#![cfg_attr(not(test), no_main)]
#![no_std]

extern crate alloc;

use kernel_devices::pci::PciRoot;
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

/// The kernel proper, on the bootstrap processor, once the boot sequence
/// has started the timer and the other processors.
async fn kernel_main(
    timer: &'static Timer,
    pci: Option<PciRoot>,
    ready: alloc::vec::Vec<CpuId>,
) -> Result<run::Completed, Error> {
    let first_ap = ready.get(1).copied();
    // Start the shutdown budget only when the cancellation path polls it.
    const SHUTDOWN_TICKS: u64 = 100;
    // Compile once before starting live devices. Run at most two stores,
    // one here and one on the first available AP.
    let shell = kernel_wasm::Program::compile(smoke::WSHELL).map_err(|error| Error::Guest {
        cpu: CpuId::BSP,
        error,
    })?;
    let mut devices = drivers::start(timer, pci).await.map_err(Error::Driver)?;
    let reader = devices.first_interface(|caps| caps.entropy.as_ref());
    let remote = run::supervise(
        async || devices.next_failure().await,
        smoke::shell(shell.clone(), timer),
        || {
            first_ap
                .map(|cpu| {
                    let mailbox = work::mailbox(cpu).ok_or(Error::Cancelled { cpu })?;
                    run::Remote::spawn(cpu, mailbox, smoke::shell(shell, timer))
                })
                .transpose()
        },
        smoke::checks(timer, reader),
        async { timer.sleep(SHUTDOWN_TICKS).await },
    )
    .await?;
    Ok(run::Completed { ready, remote })
}
