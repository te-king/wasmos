#![cfg_attr(target_arch = "x86_64", feature(abi_x86_interrupt))]
#![cfg_attr(not(test), no_main)]
#![no_std]

extern crate alloc;

use embassy_futures::join::join3;
use kernel_devices::pci::PciRoot;
use thiserror::Error;

mod arch;
mod boot;
mod drivers;
mod log;
mod memory;
mod platform;
mod work;

use arch::CpuId;
use kernel_time::Timer;

const WSHELL: &[u8] = include_bytes!(env!("CARGO_BIN_FILE_WSHELL"));

/// Each shell gets the kernel log and the shared tick clock.
struct Services<'a>(&'a Timer);

impl kernel_wasm::Host for Services<'_> {
    fn print(&self, text: &str) {
        log!("{text}");
    }

    async fn sleep(&self, ticks: u64) {
        self.0.sleep(ticks).await;
    }
}

async fn shell(timer: &Timer) -> Result<(), kernel_wasm::Error> {
    kernel_wasm::run(WSHELL, &Services(timer)).await
}

/// Where the kernel runs a second shell, if that processor has started.
const SECOND_SHELL: CpuId = CpuId::nth(1);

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
    #[error("PCI driver startup failed")]
    Driver(#[source] drivers::Error),
    #[error("PCI device failed: {0}")]
    Service(#[source] drivers::Error),
}

/// The kernel proper, on the bootstrap processor, once the boot sequence
/// has started the timer and the other processors.
pub async fn kernel_main(timer: &'static Timer, pci: Option<PciRoot>) -> Result<(), Error> {
    let devices = drivers::start(timer, pci).await.map_err(Error::Driver)?;
    devices
        .serve(run_guests(timer))
        .await
        .map_err(Error::Service)?
}

async fn run_guests(timer: &'static Timer) -> Result<(), Error> {
    // A second shell on another processor shows guests running there too.
    let there = work::spawn_on(SECOND_SHELL, shell(timer));
    let (here, (), there) = join3(shell(timer), tick_task(timer), async move {
        match there {
            Some(job) => Some(job.await),
            None => None,
        }
    })
    .await;
    here.map_err(|error| Error::Guest {
        cpu: CpuId::BSP,
        error,
    })?;
    if let Some(result) = there {
        result
            .map_err(|_| Error::Cancelled { cpu: SECOND_SHELL })?
            .map_err(|error| Error::Guest {
                cpu: SECOND_SHELL,
                error,
            })?;
    }
    Ok(())
}

async fn tick_task(timer: &Timer) {
    let mut seen = [0; 3];
    for tick in &mut seen {
        timer.next_tick().await;
        *tick = kernel_time::now();
    }
    logln!("timer: ticks {seen:?}");
}
