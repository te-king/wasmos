//! The compiled-in PCI driver registry, in match priority order.

use kernel_devices::pci::{
    self, PciRoot,
    driver::{self, Registration},
};
use kernel_time::Timer;

pub use driver::Error;

const DRIVERS: &[Registration<Timer>] = &[
    #[cfg(feature = "virtio-rng")]
    Registration::new::<driver_virtio_rng::VirtioRng>(),
    #[cfg(feature = "edu")]
    Registration::new::<driver_edu::Edu>(),
];

pub async fn run(timer: &Timer, root: Option<PciRoot>) -> Result<(), Error> {
    let Some(root) = root else { return Ok(()) };
    driver::run(pci::enumerate(root), DRIVERS, timer, |line| {
        crate::logln!("{line}")
    })
    .await
}
