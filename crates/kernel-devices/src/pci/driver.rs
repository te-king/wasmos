//! Bind compiled-in PCI drivers to the functions discovered at boot.
//!
//! A [`Registration`] combines three independent choices.
//!
//! - The [`PciDriver`] matches a vendor and device ID and owns the function.
//! - The caller's [`Diagnostic`] checks the instance before it goes live.
//! - [`Publish`] converts the driver's interface into the type the registry
//!   stores for each live service.
//!
//! [`start`] selects the first matching registration in slice order. It can
//! start several instances of the same driver. Each has its own [`Binding`]
//! and deadline. Once startup completes, poll [`Devices::next_failure`]
//! concurrently with the workload so interrupt-driven clients can progress.

use alloc::{boxed::Box, vec::Vec};
use core::pin::Pin;

use embassy_futures::select::{Either, select, select_slice};

use super::{Address, DeviceId, Found, Function};
use crate::Timer;

pub use crate::driver::{Driver, STARTUP_TICKS, StartupTimeout};

/// A driver that takes ownership of one claimed PCI [`Function`].
pub trait PciDriver: Driver<Resources = Function> {
    /// Test the enumeration snapshot without touching hardware.
    ///
    /// Recheck [`Function::id`] in [`Driver::start`] before interpreting
    /// device-specific registers. A failed start does not retry other drivers.
    fn supports(id: DeviceId) -> bool;
}

/// Convert a driver-specific interface into the registry's common type.
///
/// Choose `()` to discard all handles while keeping services running,
/// `Option<I>` to retain a single kind, or implement this trait for a
/// struct with fields for each interface the kernel uses.
pub trait Publish<I> {
    /// Store or discard the handle after the diagnostic succeeds.
    fn publish(interface: I) -> Self;
}

impl<I> Publish<I> for () {
    fn publish(_: I) {}
}

impl<I> Publish<I> for Option<I> {
    fn publish(interface: I) -> Self {
        Some(interface)
    }
}

/// A caller-selected boot check for driver `D`. Use `()` to skip it.
///
/// The check shares the startup deadline. If it needs interrupts, it must
/// service them while borrowing the driver. The registry starts polling
/// [`Driver::service`] only after the check succeeds.
pub trait Diagnostic<D: Driver> {
    /// Test the initialized device at `address`. Returning an error prevents
    /// publication and drops this instance.
    fn check(device: &mut D, address: Address) -> impl Future<Output = Result<(), D::Error>>;
}

impl<D: Driver> Diagnostic<D> for () {
    async fn check(_: &mut D, _: Address) -> Result<(), D::Error> {
        Ok(())
    }
}

/// One driver instance, even when several functions use the same driver.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Binding {
    /// PCI function claimed by this instance.
    pub address: Address,
    /// [`Driver::NAME`] of the selected registration.
    pub driver: &'static str,
}

impl Binding {
    /// Attach this instance's identity to a failure, including failures
    /// observed through a published handle.
    pub fn error(self, source: impl Into<Box<dyn core::error::Error>>) -> Error {
        Error {
            binding: self,
            source: source.into(),
        }
    }
}

/// A startup, diagnostic, service or client failure tied to one PCI function.
#[derive(Debug, thiserror::Error)]
#[error("{} at {}: {source}", .binding.driver, .binding.address)]
pub struct Error {
    /// Driver and function that failed.
    pub binding: Binding,
    /// Original cause, including [`StartupTimeout`] for the shared deadline.
    #[source]
    pub source: Box<dyn core::error::Error>,
}

/// A selected handle retains the identity of the device that published it.
pub struct Interface<I> {
    /// Identity to use when reporting a client operation's failure.
    pub binding: Binding,
    /// Clone of the selected handle. Its driver remains in [`Devices`].
    pub handle: I,
}

struct Service<P> {
    binding: Binding,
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

/// One entry in an ordered driver table.
///
/// `T` supplies deadlines and `P` stores published handles. Erasing the
/// concrete driver's future type lets different drivers share one slice.
/// Only matched functions allocate startup futures.
pub struct Registration<T, P = ()> {
    name: &'static str,
    supports: fn(DeviceId) -> bool,
    start: fn(Found, &T) -> Task<'_, P>,
}

impl<T: Timer, P: 'static> Registration<T, P> {
    /// Register driver `D` with diagnostic `C`. Construction is constant
    /// and touches no hardware.
    ///
    /// # Examples
    ///
    /// Keep the entropy reader and skip the optional boot diagnostic.
    /// The example runs against one simulated VirtIO RNG. The caller
    /// supplies the root and clock.
    ///
    /// ```
    /// # mod support { include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/support/mod.rs")); }
    /// # let root = support::rng().root();
    /// # let timer = support::Now;
    /// # embassy_futures::block_on(async {
    /// use driver_virtio_rng::{Reader, VirtioRng};
    /// use kernel_devices::pci::{self, driver::{self, Registration}};
    ///
    /// let drivers = [Registration::<_, Option<Reader>>::new::<VirtioRng, ()>()];
    /// let devices = driver::start(pci::enumerate(root), &drivers, &timer).await?;
    /// let entropy = devices.first_interface(Option::as_ref).unwrap();
    /// assert_eq!(entropy.binding.driver, "virtio-rng");
    /// # Ok::<(), driver::Error>(())
    /// # }).unwrap();
    /// ```
    pub const fn new<D: PciDriver, C: Diagnostic<D>>() -> Self
    where
        P: Publish<D::Interface>,
    {
        Self {
            name: D::NAME,
            supports: D::supports,
            start: |found, timer| {
                Box::pin(async move {
                    let binding = Binding {
                        address: found.identity.address,
                        driver: D::NAME,
                    };
                    let (mut device, interface) =
                        crate::driver::bind::<D>(found.claim(), timer, async |device| {
                            C::check(device, binding.address).await
                        })
                        .await
                        .map_err(|e| binding.error(e))?;
                    Ok(Service {
                        binding,
                        interface: P::publish(interface),
                        task: Box::pin(async move { binding.error(device.service().await) }),
                    })
                })
            },
        }
    }
}

/// Live drivers, their service futures and the handles retained by [`Publish`].
///
/// No background tasks are spawned. Dropping this collection drops the
/// remaining services and their drivers.
#[derive(Default)]
pub struct Devices<P = ()>(Vec<Service<P>>);

impl<P> Devices<P> {
    /// Clone the handle with the lowest PCI address for which `get` returns
    /// `Some`, independent of discovery and startup order.
    ///
    /// Returns `None` if no live device exposes the requested interface.
    /// The clone leaves the collection free for [`Self::next_failure`].
    pub fn first_interface<I: Clone>(
        &self,
        get: impl Fn(&P) -> Option<&I>,
    ) -> Option<Interface<I>> {
        self.0
            .iter()
            .filter_map(|s| Some((s, get(&s.interface)?)))
            .min_by_key(|(service, _)| service.binding.address)
            .map(|(service, handle)| Interface {
                binding: service.binding,
                handle: handle.clone(),
            })
    }
}

impl<P: Unpin> Devices<P> {
    /// Poll live services until one fails, removing the failed driver and
    /// returning its error. An empty collection stays pending.
    ///
    /// Poll this alongside clients, including during shutdown if they still
    /// depend on device completions. Call it again after an error to keep
    /// servicing healthy devices.
    ///
    /// # Cancellation safety
    ///
    /// Dropping a pending wait leaves the underlying service futures in
    /// place. Progress resumes when the next wait is polled.
    pub async fn next_failure(&mut self) -> Error {
        let (err, index) = select_slice(Pin::new(self.0.as_mut_slice())).await;
        drop(self.0.swap_remove(index));
        err
    }
}

/// Match the entire inventory, then start all matched drivers concurrently.
///
/// Each function goes to the first matching registration. Scanning finishes
/// before any claim can change configuration space. Unmatched devices stay
/// untouched. An empty inventory or no matches produces an empty [`Devices`].
///
/// Each match gets its own [`crate::driver::bind`] deadline. The calling
/// executor services successful devices while other checks are pending.
/// After this returns, the caller drives [`Devices::next_failure`].
///
/// # Errors
///
/// Each startup, check or service fault is logged immediately at `Error`
/// on the `pci` target. The first observed error is returned after all
/// other starts finish or time out. Their deadlines do not restart.
///
/// # Cancellation safety
///
/// Cancellation drops both pending starts and running drivers. A failed
/// batch also drops all remaining drivers before returning the error.
/// Neither path restores the original firmware configuration.
pub async fn start<T: Timer, P: Unpin + 'static>(
    devices: impl IntoIterator<Item = Found>,
    drivers: &[Registration<T, P>],
    timer: &T,
) -> Result<Devices<P>, Error> {
    let mut tasks = Vec::new();
    for found in devices {
        found.identity.report();
        if let Some(driver) = drivers.iter().find(|d| (d.supports)(found.id())) {
            log::info!(target: "pci", "pci: {} -> {}", found.identity.address, driver.name);
            tasks.push((driver.start)(found, timer));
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
                log::error!(target: "pci", "pci: {err}");
                first_error.get_or_insert(err);
            }
        }
    }
    match first_error {
        Some(err) => Err(err),
        None => Ok(running),
    }
}
