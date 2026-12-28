//! The compiled-in PCI driver registry, in match priority order.

use kernel_devices::pci::{
    self, PciRoot,
    driver::{self, Devices, Registration},
};
use kernel_time::Timer;

pub use driver::Error;

#[cfg(feature = "virtio-rng")]
use driver_virtio_rng::Reader;

#[derive(Default)]
pub struct Capabilities {
    #[cfg(feature = "virtio-rng")]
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
    Registration::new::<driver_virtio_rng::VirtioRng, crate::smoke::Boot>(),
    #[cfg(feature = "edu")]
    Registration::new::<driver_edu::Edu, crate::smoke::Boot>(),
];

pub async fn start(
    timer: &'static Timer,
    root: Option<PciRoot>,
) -> Result<Devices<Capabilities>, Error> {
    let Some(root) = root else {
        return Ok(Devices::default());
    };
    driver::start(pci::enumerate(root), DRIVERS, &DeviceTimer(timer), |line| {
        log::info!("{line}")
    })
    .await
}
