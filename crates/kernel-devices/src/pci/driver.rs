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

/// A successful check can publish a kernel-chosen interface alongside
/// the live service. Use `()` to skip checks and publish nothing.
pub trait Diagnostic<D: Driver, P = ()> {
    fn check(
        device: &mut D,
        address: Address,
        log: Log,
    ) -> impl Future<Output = Result<P, D::Error>>;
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

struct Service<P> {
    address: Address,
    interface: P,
    task: Pin<Box<dyn Future<Output = Error>>>,
}

impl<P: Unpin> Future for Service<P> {
    type Output = Error;

    fn poll(self: Pin<&mut Self>, cx: &mut core::task::Context<'_>) -> core::task::Poll<Error> {
        self.get_mut().task.as_mut().poll(cx)
    }
}

type Task<'a, P> = Pin<Box<dyn Future<Output = Result<Service<P>, Error>> + 'a>>;

/// A table entry erases the concrete driver's future type. Allocate only
/// for matched functions, never for each candidate during enumeration.
pub struct Registration<T, P = ()> {
    name: &'static str,
    supports: fn(&Found) -> bool,
    start: fn(Found, &T, Log) -> Task<'_, P>,
}

impl<T: Timer, P: 'static> Registration<T, P> {
    pub const fn new<D: Driver, C: Diagnostic<D, P>>() -> Self {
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
                        let interface = C::check(&mut device, address, log).await?;
                        Ok::<_, D::Error>((device, interface))
                    };
                    // Completion observed on the deadline wins. Never time
                    // out an already running device.
                    let (mut device, interface) =
                        match select(startup, timer.sleep(STARTUP_TICKS)).await {
                            Either::First(Ok(device)) => device,
                            Either::First(Err(err)) => return Err(failure(Box::new(err))),
                            Either::Second(()) => return Err(failure(Box::new(StartupTimeout))),
                        };
                    Ok(Service {
                        address,
                        interface,
                        task: Box::pin(async move { failure(Box::new(device.service().await)) }),
                    })
                })
            },
        }
    }
}

/// Owns all successfully started devices until the kernel finishes its work.
#[derive(Default)]
pub struct Devices<P = ()>(Vec<Service<P>>);

impl<P: Clone> Devices<Option<P>> {
    /// Select by PCI address, independent of discovery and startup order.
    pub fn first_interface(&self) -> Option<(Address, P)> {
        self.0
            .iter()
            .filter_map(|s| Some((s.address, s.interface.as_ref()?)))
            .min_by_key(|(address, _)| *address)
            .map(|(address, interface)| (address, interface.clone()))
    }
}

impl<P: Unpin> Devices<P> {
    /// Service all devices until one fails. Stop the failed device and
    /// leave the others with the caller for the rest of shutdown. With no
    /// devices this stays pending. Cancelling the wait preserves services.
    pub async fn next_failure(&mut self) -> Error {
        let (err, index) = select_slice(Pin::new(self.0.as_mut_slice())).await;
        drop(self.0.swap_remove(index));
        err
    }
}

/// Select the first matching registration for each function. Finish scanning
/// before any claims can change configuration space. Unmatched functions
/// stay untouched. Run all matches concurrently on the calling executor.
/// Service each device as soon as its check passes. Report failures immediately,
/// then return the first after all starts have completed or timed out.
pub async fn start<T: Timer, P: Unpin + 'static>(
    devices: impl IntoIterator<Item = Found>,
    drivers: &[Registration<T, P>],
    timer: &T,
    log: Log,
) -> Result<Devices<P>, Error> {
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
