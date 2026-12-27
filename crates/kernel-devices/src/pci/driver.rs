//! Bind compiled-in PCI drivers to the functions discovered at boot.

use alloc::{boxed::Box, vec::Vec};
use core::{fmt::Arguments, future::pending, pin::Pin};

use embassy_futures::select::{Either, select, select_slice};

use super::{Address, Found, Function};
use crate::Timer;

/// Per-function budget for startup and the boot check together, nominally
/// five seconds. This includes any shorter, device-specific reset deadlines.
pub const STARTUP_TICKS: u64 = 500;

#[derive(Debug, thiserror::Error)]
#[error("startup timed out after {STARTUP_TICKS} ticks")]
pub struct StartupTimeout;

/// A line of diagnostic output, consumed synchronously.
pub type Log = fn(Arguments<'_>);

/// One live instance per claimed function. Dropping it must stop the device
/// or retain any memory it could still access, even on cancellation.
pub trait Driver: Sized + 'static {
    const NAME: &'static str;
    type Error: core::error::Error + 'static;

    fn supports(found: &Found) -> bool;

    /// Yield while waiting for hardware. Startup can be cancelled at any await.
    fn start(
        function: Function,
        timer: &impl Timer,
    ) -> impl Future<Output = Result<Self, Self::Error>>;

    /// Service the device until failure or shutdown. Polled devices can idle.
    fn service(&mut self) -> impl Future<Output = Self::Error> {
        pending()
    }
}

/// Boot policy is separate from binding a driver. Use `()` to skip checks.
pub trait Diagnostic<D: Driver> {
    fn check(
        device: &mut D,
        address: Address,
        log: Log,
    ) -> impl Future<Output = Result<(), D::Error>>;
}

impl<D: Driver> Diagnostic<D> for () {
    async fn check(_: &mut D, _: Address, _: Log) -> Result<(), D::Error> {
        Ok(())
    }
}

/// Keep the address as well as the cause when several devices use one driver.
#[derive(Debug, thiserror::Error)]
#[error("{driver} at {address}: {source}")]
pub struct Error {
    pub address: Address,
    pub driver: &'static str,
    #[source]
    pub source: Box<dyn core::error::Error>,
}

type Service = Pin<Box<dyn Future<Output = Error>>>;
type Task<'a> = Pin<Box<dyn Future<Output = Result<Service, Error>> + 'a>>;

/// A table entry erases the concrete driver's future type. Allocate only
/// for matched functions, never for each candidate during enumeration.
pub struct Registration<T> {
    name: &'static str,
    supports: fn(&Found) -> bool,
    start: fn(Found, &T, Log) -> Task<'_>,
}

impl<T: Timer> Registration<T> {
    pub const fn new<D: Driver, C: Diagnostic<D>>() -> Self {
        Self {
            name: D::NAME,
            supports: D::supports,
            start: |found, timer, log| {
                Box::pin(async move {
                    let address = found.identity.address;
                    let failure = move |source| Error {
                        address,
                        driver: D::NAME,
                        source,
                    };
                    let startup = async {
                        let mut device = D::start(found.claim(), timer).await?;
                        C::check(&mut device, address, log).await?;
                        Ok::<_, D::Error>(device)
                    };
                    // Completion observed on the deadline wins. Never time
                    // out an already running device.
                    let mut device = match select(startup, timer.sleep(STARTUP_TICKS)).await {
                        Either::First(Ok(device)) => device,
                        Either::First(Err(err)) => return Err(failure(Box::new(err))),
                        Either::Second(()) => return Err(failure(Box::new(StartupTimeout))),
                    };
                    let service: Service =
                        Box::pin(async move { failure(Box::new(device.service().await)) });
                    Ok(service)
                })
            },
        }
    }
}

/// Owns all successfully started devices until the kernel finishes its work.
#[derive(Default)]
pub struct Devices(Vec<Service>);

impl Devices {
    /// Service all devices until one fails. Stop the failed device and
    /// leave the others with the caller for the rest of shutdown. With no
    /// devices this stays pending. Cancelling the wait preserves services.
    pub async fn next_failure(&mut self) -> Error {
        let (err, index) = select_slice(Pin::new(self.0.as_mut_slice())).await;
        drop(self.0.swap_remove(index));
        err
    }

    /// For self-contained work, drop the work future and all devices when
    /// either side finishes. Use [`Self::next_failure`] when the caller
    /// must cancel and join jobs on other processors before teardown.
    pub async fn serve<R>(mut self, work: impl Future<Output = R>) -> Result<R, Error> {
        match select(self.next_failure(), work).await {
            Either::First(err) => Err(err),
            Either::Second(result) => Ok(result),
        }
    }
}

/// Select the first matching registration for each function. Finish scanning
/// before any claims can change configuration space. Unmatched functions
/// stay untouched. Run all matches concurrently on the calling executor.
/// Service each device as soon as its check passes. Report failures immediately,
/// then return the first after all starts have completed or timed out.
pub async fn start<T: Timer>(
    devices: impl IntoIterator<Item = Found>,
    drivers: &[Registration<T>],
    timer: &T,
    log: Log,
) -> Result<Devices, Error> {
    let mut tasks = Vec::new();
    for found in devices {
        log(format_args!("pci: {found}"));
        if let Some(driver) = drivers.iter().find(|d| (d.supports)(&found)) {
            log(format_args!(
                "pci: {} -> {}",
                found.identity.address, driver.name
            ));
            tasks.push((driver.start)(found, timer, log));
        }
    }

    let mut running = Devices(Vec::with_capacity(tasks.len()));
    let mut first_error = None;
    while !tasks.is_empty() {
        // Poll live services first so a fault ready alongside the last
        // startup result is still reported. Both selectors borrow their
        // futures, so the losing side keeps its state and deadlines.
        let starts = select_slice(Pin::new(tasks.as_mut_slice()));
        let result = match select(running.next_failure(), starts).await {
            Either::First(err) => Err(err),
            Either::Second((result, index)) => {
                drop(tasks.swap_remove(index));
                result
            }
        };
        match result {
            Ok(service) => running.0.push(service),
            Err(err) => {
                log(format_args!("pci: {err}"));
                first_error.get_or_insert(err);
            }
        }
    }
    match first_error {
        Some(err) => Err(err),
        None => Ok(running),
    }
}
