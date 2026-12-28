//! Common lifecycle for platform and bus devices.
use crate::Timer;
use alloc::boxed::Box;
use core::{fmt::Arguments, future::pending};
use embassy_futures::select::{Either, select};

/// Per-device budget for startup and the boot check together, nominally
/// five seconds. This includes any shorter, device-specific reset deadlines.
pub const STARTUP_TICKS: u64 = 500;

#[derive(Debug, thiserror::Error)]
#[error("startup timed out after {STARTUP_TICKS} ticks")]
pub struct StartupTimeout;

/// A line of diagnostic output, consumed synchronously.
pub type Log = fn(Arguments<'_>);

/// One live instance per claimed device. Dropping it must stop the device
/// or retain any memory it could still access, even on cancellation.
pub trait Driver: Sized + 'static {
    const NAME: &'static str;
    type Error: core::error::Error + 'static;

    type Resources;
    type Interface;

    /// A handle to the live device. The driver keeps ownership of hardware.
    fn interface(&self) -> Self::Interface;

    /// Yield while waiting for hardware. Startup can be cancelled at any await.
    fn start(
        resources: Self::Resources,
        timer: &impl Timer,
    ) -> impl Future<Output = Result<Self, Self::Error>>;

    /// Service the device until failure or shutdown. Polled devices can idle.
    fn service(&mut self) -> impl Future<Output = Self::Error> {
        pending()
    }
}

/// Resources have already been exclusively claimed by the provider.
/// One deadline covers startup and the optional check. Publish only on success.
pub async fn bind<D: Driver>(
    resources: D::Resources,
    timer: &impl Timer,
    check: impl AsyncFnOnce(&mut D) -> Result<(), D::Error>,
) -> Result<(D, D::Interface), Box<dyn core::error::Error>> {
    let startup = async {
        let mut device = D::start(resources, timer).await?;
        check(&mut device).await?;
        Ok::<_, D::Error>(device)
    };
    match select(startup, timer.sleep(STARTUP_TICKS)).await {
        Either::First(result) => {
            let device = result?;
            let interface = device.interface();
            Ok((device, interface))
        }
        Either::Second(()) => Err(Box::new(StartupTimeout)),
    }
}
