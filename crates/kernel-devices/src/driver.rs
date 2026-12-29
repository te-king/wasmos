//! Start a driver with resources its caller has already reserved.
//!
//! [`bind`] handles a single device. It starts the [`Driver`], runs the
//! caller's diagnostic and only then asks the driver for its interface.
//! Board code can call it directly. The [PCI registry](crate::pci::driver)
//! uses the same sequence for each matched function.
//!
//! The caller owns the returned driver. Keep it alive while clients use
//! the interface and poll [`Driver::service`] if it needs background work.

use crate::Timer;
use alloc::boxed::Box;
use core::future::pending;
use embassy_futures::select::{Either, select};

/// Per-device budget for startup and the boot check together, nominally
/// five seconds. This includes any shorter, device-specific reset deadlines.
pub const STARTUP_TICKS: u64 = 500;

/// [`bind`] ran out of time during startup or the diagnostic.
///
/// Downcast the returned error to this type to distinguish the outer
/// deadline from a device-specific timeout.
#[derive(Debug, thiserror::Error)]
#[error("startup timed out after {STARTUP_TICKS} ticks")]
pub struct StartupTimeout;

/// The owner of one device, from initialization through shutdown.
///
/// Dropping the owner must stop the device or retain any memory the device
/// could still access. Apply the same rule to partially initialized state
/// held across an await in [`start`](Self::start).
pub trait Driver: Sized + 'static {
    /// Stable driver name for diagnostics. PCI logs also include the address.
    const NAME: &'static str;
    /// Failure reported by startup, a device check or the live service.
    type Error: core::error::Error + 'static;

    /// Input reserved by the caller, such as a UART port or [`crate::pci::Function`].
    type Resources;
    /// Client-facing handle. Use `()` when only the owner needs the device.
    type Interface;

    /// Produce a handle without transferring hardware ownership.
    ///
    /// A client can retain the handle after shutdown. Define how such uses
    /// fail without accessing released resources.
    fn interface(&self) -> Self::Interface;

    /// Initialize the device, yielding while waiting for hardware.
    ///
    /// # Errors
    ///
    /// Return a driver error if the resources are unsuitable or initialization
    /// fails. A PCI driver should recheck the live device ID before mapping it.
    ///
    /// # Cancellation safety
    ///
    /// [`bind`] may drop this future at any suspension point. Establish cleanup
    /// for hardware state before yielding, even before constructing `Self`.
    fn start(
        resources: Self::Resources,
        timer: &impl Timer,
    ) -> impl Future<Output = Result<Self, Self::Error>>;

    /// Process device events until a fault occurs.
    ///
    /// Returning means failure. Normal shutdown drops the future and owner.
    /// The default stays pending for devices that need no background work.
    fn service(&mut self) -> impl Future<Output = Self::Error> {
        pending()
    }
}

/// Start one driver and return its owner and interface after `check` succeeds.
///
/// Supply exclusively reserved resources. [`Driver::start`] and `check`
/// share [`STARTUP_TICKS`]. The check borrows the device before its service
/// is running, so it must drive any completions it depends on. Use
/// `async |_| Ok(())` to skip the check.
///
/// # Errors
///
/// Returns the original driver or diagnostic error, or [`StartupTimeout`]
/// when the shared deadline wins.
///
/// # Cancellation safety
///
/// Cancellation drops the pending startup or check and any constructed
/// driver. No interface is published. Hardware cleanup belongs to the driver.
///
/// # Examples
///
/// Bind a console directly to a reserved writer and test it before use.
/// The console task owns the writer, so it needs no separate handle.
/// This example uses a `String` in place of the board's serial port.
///
/// ```
/// use core::fmt::{self, Write};
/// use kernel_devices::{Timer, driver::{Driver, bind}};
///
/// struct Console<W>(W);
///
/// impl<W: Write + 'static> Driver for Console<W> {
///     const NAME: &'static str = "console";
///     type Resources = W;
///     type Interface = ();
///     type Error = fmt::Error;
///
///     async fn start(port: W, _: &impl Timer) -> Result<Self, Self::Error> {
///         Ok(Self(port))
///     }
///
///     fn interface(&self) {}
/// }
///
/// # struct Clock;
/// # impl Timer for Clock {
/// #     async fn within(&self, _: u64, done: impl Fn() -> bool) -> bool { done() }
/// # }
/// # let timer = Clock;
/// # embassy_futures::block_on(async {
/// let port = String::new();
/// let (console, ()) = bind::<Console<_>>(port, &timer, async |console| {
///     console.0.write_str("ready")
/// }).await?;
/// assert_eq!(console.0, "ready");
/// # Ok::<(), Box<dyn core::error::Error>>(())
/// # }).unwrap();
/// ```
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
