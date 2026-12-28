//! The compiled-in PCI driver registry, in match priority order.

use kernel_devices::pci::{
    self, PciRoot,
    driver::{self, Devices, Registration},
};
use kernel_time::Timer;

pub use driver::Error;

#[cfg(feature = "virtio-rng")]
pub type Reader = driver_virtio_rng::Reader;
#[cfg(not(feature = "virtio-rng"))]
pub type Reader = core::convert::Infallible;

#[derive(Default)]
pub struct Capabilities {
    pub(super) entropy: Option<Reader>,
}

impl driver::Publish<()> for Capabilities {
    fn publish(_: ()) -> Self {
        Self::default()
    }
}

#[cfg(feature = "virtio-rng")]
impl driver::Publish<Reader> for Capabilities {
    fn publish(reader: Reader) -> Self {
        Self {
            entropy: Some(reader),
        }
    }
}

pub(super) struct DeviceTimer(pub(super) &'static Timer);

impl kernel_devices::Timer for DeviceTimer {
    fn sleep(&self, periods: u64) -> impl Future<Output = ()> {
        self.0.sleep(periods)
    }

    fn within(&self, periods: u64, done: impl Fn() -> bool) -> impl Future<Output = bool> {
        self.0.within(periods, done)
    }
}

const DRIVERS: &[Registration<DeviceTimer, Capabilities>] = &[
    #[cfg(feature = "virtio-rng")]
    Registration::new::<driver_virtio_rng::VirtioRng, Boot>(),
    #[cfg(feature = "edu")]
    Registration::new::<driver_edu::Edu, Boot>(),
];

pub async fn start(
    timer: &'static Timer,
    root: Option<PciRoot>,
) -> Result<Devices<Capabilities>, Error> {
    let Some(root) = root else {
        return Ok(Devices::default());
    };
    driver::start(pci::enumerate(root), DRIVERS, &DeviceTimer(timer), |line| {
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
        use embedded_io_async::Read;

        let (a, b) = device
            .with_entropy(async |entropy| {
                let (mut first, mut second) = (entropy, entropy);
                join(
                    first.read_exact(&mut [0; 16]),
                    second.read_exact(&mut [0; 16]),
                )
                .await
            })
            .await?;
        a?;
        b?;
        log(format_args!("entropy: {address} two 16-byte reads passed"));
        Ok(())
    }
}
