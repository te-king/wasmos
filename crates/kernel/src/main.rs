#![cfg_attr(target_arch = "x86_64", feature(abi_x86_interrupt))]
#![no_main]
#![no_std]

extern crate alloc;

use alloc::vec::Vec;

use futures_util::{
    StreamExt,
    future::{OptionFuture, join, join4},
    stream,
};
use thiserror::Error;

mod arch;
mod entropy;
mod executor;
mod guest;
mod host;
mod log;
mod pci;
mod sync;
mod timer;
mod virtio;
mod work;

use arch::{CpuId, PciRoot};
use timer::Timer;

const WSHELL: &[u8] = include_bytes!(env!("CARGO_BIN_FILE_WSHELL"));

/// Where the kernel runs a second shell, if that processor has started.
const SECOND_SHELL: CpuId = CpuId::nth(1);

/// Why the kernel proper failed.
#[derive(Debug, Error)]
pub enum Error {
    /// A guest failed, trapping or failing to load.
    #[error("cpu {cpu}: guest: {error}")]
    Guest { cpu: CpuId, error: wasmi::Error },
    #[error("there is no entropy device")]
    NoEntropy,
    #[error("entropy: {0}")]
    Entropy(#[from] entropy::Error),
}

/// The kernel proper, on the bootstrap processor, once the boot sequence
/// has started the timer and the other processors.
pub async fn kernel_main(timer: &'static Timer, pci: PciRoot) -> Result<(), Error> {
    // A second shell on another processor shows guests running there too.
    let there: OptionFuture<_> = work::spawn_on(SECOND_SHELL, guest::run(WSHELL, timer)).into();
    let (here, (), entropy, there) = join4(
        guest::run(WSHELL, timer),
        tick_task(timer),
        entropy_task(timer, pci),
        there,
    )
    .await;
    entropy?;
    here.map_err(|error| Error::Guest {
        cpu: CpuId::BSP,
        error,
    })?;
    there.transpose().map_err(|error| Error::Guest {
        cpu: SECOND_SHELL,
        error,
    })?;
    Ok(())
}

/// Lists the PCI devices, and makes two requests at once of the entropy
/// device. It has to be there, so that a boot always tests the driver.
async fn entropy_task(timer: &Timer, pci: PciRoot) -> Result<(), Error> {
    let found: Vec<_> = pci::enumerate(pci).collect();
    for found in &found {
        logln!("pci: {found}");
    }
    let function = found
        .into_iter()
        .find(entropy::supports)
        .ok_or(Error::NoEntropy)?
        .claim();
    let (a, b) = entropy::serve(function, timer, async |entropy| {
        join(entropy.random(), entropy.random()).await
    })
    .await?;
    let (a, b) = (u128::from_le_bytes(a?), u128::from_le_bytes(b?));
    logln!("entropy: {a:032x} {b:032x}");
    Ok(())
}

async fn tick_task(timer: &Timer) {
    let seen: Vec<u64> = stream::iter(0..3)
        .then(|_| async {
            timer.next_tick().await;
            timer::now()
        })
        .collect()
        .await;
    logln!("timer: ticks {seen:?}");
}
