//! The device drivers in this build: a crate and a feature for each.

use alloc::vec::Vec;

use kernel_devices::pci::{self, Found, PciRoot};
use thiserror::Error;

use crate::logln;
use kernel_time::Timer;

/// Why a driver failed.
#[derive(Debug, Error)]
pub enum Error {
    #[cfg(feature = "virtio-rng")]
    #[error("there is no entropy device")]
    NoEntropy,
    #[cfg(feature = "virtio-rng")]
    #[error("entropy: {0}")]
    Entropy(#[from] driver_virtio_rng::Error),
}

/// Lists the PCI devices, then runs each driver on its own.
pub async fn run(timer: &Timer, root: Option<PciRoot>) -> Result<(), Error> {
    let Some(root) = root else { return Ok(()) };
    let found: Vec<_> = pci::enumerate(root).collect();
    for found in &found {
        logln!("pci: {found}");
    }
    entropy(timer, found).await
}

/// Makes two entropy requests, concurrently when the queue permits.
/// Require the device so that a boot always tests the driver.
#[cfg(feature = "virtio-rng")]
async fn entropy(timer: &Timer, found: Vec<Found>) -> Result<(), Error> {
    use driver_virtio_rng::{serve, supports};
    use embassy_futures::join::join;

    let function = found
        .into_iter()
        .find(supports)
        .ok_or(Error::NoEntropy)?
        .claim();
    let (a, b) = serve(function, timer, async |entropy| {
        if entropy.capacity() == 1 {
            (entropy.random().await, entropy.random().await)
        } else {
            join(entropy.random(), entropy.random()).await
        }
    })
    .await?;
    let (a, b) = (u128::from_le_bytes(a?), u128::from_le_bytes(b?));
    logln!("entropy: {a:032x} {b:032x}");
    Ok(())
}

#[cfg(not(feature = "virtio-rng"))]
async fn entropy(_: &Timer, _: Vec<Found>) -> Result<(), Error> {
    Ok(())
}
