//! Typestate building blocks for device lifecycles.
//!
//! Drivers can parameterise their types on [`DeviceState`] markers—or wrap
//! their hardware resources in [`Device<H, S>`]—so operations like I/O
//! submission only exist once initialisation transitions have succeeded.

use core::marker::PhantomData;

mod sealed {
    pub trait Sealed {}
}

/// Marker trait for a device's compile-time lifecycle state.
pub trait DeviceState: sealed::Sealed {}

/// Freshly discovered or reset hardware, before feature negotiation or queue
/// setup.
pub struct Reset;

/// Hardware whose features and resources (queues, IRQs, DMA rings) have been
/// configured, ready to be enabled.
pub struct Configured;

/// Fully initialised hardware ready to service I/O requests.
pub struct Ready;

impl sealed::Sealed for Reset {}
impl DeviceState for Reset {}

impl sealed::Sealed for Configured {}
impl DeviceState for Configured {}

impl sealed::Sealed for Ready {}
impl DeviceState for Ready {}

/// Generic typestate wrapper pairing owned hardware resources `H` with a
/// compile-time [`DeviceState`] `S`.
pub struct Device<H, S: DeviceState = Reset> {
    hardware: H,
    _state: PhantomData<S>,
}

impl<H> Device<H, Reset> {
    /// Wraps freshly acquired hardware resources in the [`Reset`] state.
    #[inline]
    pub const fn new(hardware: H) -> Self {
        Self {
            hardware,
            _state: PhantomData,
        }
    }
}

impl<H, S: DeviceState> Device<H, S> {
    /// Borrows the underlying hardware resources.
    #[inline]
    pub const fn hardware(&self) -> &H {
        &self.hardware
    }

    /// Mutably borrows the underlying hardware resources.
    #[inline]
    pub const fn hardware_mut(&mut self) -> &mut H {
        &mut self.hardware
    }

    /// Unwraps and returns the underlying hardware resources.
    #[inline]
    pub fn into_hardware(self) -> H {
        self.hardware
    }

    /// Consumes this device in state `S` and returns it in state `Next`.
    #[inline]
    pub fn transition<Next: DeviceState>(self) -> Device<H, Next> {
        Device {
            hardware: self.hardware,
            _state: PhantomData,
        }
    }
}
