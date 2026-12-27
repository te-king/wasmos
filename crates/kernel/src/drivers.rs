//! The compiled-in PCI driver registry, in match priority order.

use kernel_devices::pci::{
    self, PciRoot,
    driver::{self, Devices, Registration},
};
use kernel_time::Timer;

pub use driver::Error;

const DRIVERS: &[Registration<Timer>] = &[
    #[cfg(feature = "virtio-rng")]
    Registration::new::<driver_virtio_rng::VirtioRng, Boot>(),
    #[cfg(feature = "edu")]
    Registration::new::<driver_edu::Edu, Boot>(),
];

pub async fn start(timer: &Timer, root: Option<PciRoot>) -> Result<Devices, Error> {
    let Some(root) = root else {
        return Ok(Devices::default());
    };
    driver::start(pci::enumerate(root), DRIVERS, timer, |line| {
        crate::logln!("{line}")
    })
    .await
}

#[cfg(any(feature = "virtio-rng", feature = "edu"))]
struct Boot;

#[cfg(feature = "edu")]
impl driver::Diagnostic<driver_edu::Edu> for Boot {
    async fn check(
        device: &mut driver_edu::Edu,
        address: pci::Address,
        log: driver::Log,
    ) -> Result<(), driver_edu::Error> {
        let (major, minor) = device.version();
        device.check_liveness()?;
        log(format_args!(
            "edu: {address} version {major}.{minor}, liveness passed"
        ));
        Ok(())
    }
}

#[cfg(feature = "virtio-rng")]
impl driver::Diagnostic<driver_virtio_rng::VirtioRng> for Boot {
    async fn check(
        device: &mut driver_virtio_rng::VirtioRng,
        address: pci::Address,
        log: driver::Log,
    ) -> Result<(), driver_virtio_rng::Error> {
        use embassy_futures::join::join;

        let (a, b) = device
            .with_entropy(async |entropy| {
                if entropy.capacity() == 1 {
                    (entropy.random::<16>().await, entropy.random::<16>().await)
                } else {
                    join(entropy.random::<16>(), entropy.random::<16>()).await
                }
            })
            .await?;
        a?;
        b?;
        log(format_args!("entropy: {address} two 16-byte reads passed"));
        Ok(())
    }
}
