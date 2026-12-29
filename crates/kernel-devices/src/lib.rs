//! Bind devices to compiled-in drivers and keep them running.
//!
//! Drivers depend on this `no_std` crate. The kernel supplies a [`Timer`] for
//! deadlines and, for PCI, a [`Platform`] for access to hardware. The host
//! can supply both in tests. The crate uses `alloc` for register ranges,
//! pending starts, live services and errors.
//!
//! # Where to start
//!
//! - **Implement a driver.** [`driver::Driver`] separates the resources
//!   consumed at startup from the interface handed to clients. For a board
//!   device such as a UART, give the reserved resources to [`driver::bind`].
//! - **Discover PCI devices.** Use [`pci::scan`] for a read-only inventory.
//!   To bind drivers, pass [`pci::enumerate`] a unique [`pci::PciRoot`] and
//!   give its results to [`pci::driver::start`].
//! - **Set up a VirtIO queue.** [`virtio`] takes a claimed PCI function
//!   through reset and negotiation before enabling direct memory access (DMA).
//! - **Run clients.** Keep polling [`pci::driver::Devices::next_failure`]
//!   alongside work that uses the published interfaces. This drives the
//!   interrupt handlers' deferred work on the calling executor.
//!
//! # Ownership and hardware
//!
//! Safe code can consume a claim only once. The platform must still establish
//! that configuration accesses, mappings and interrupt routes reach the
//! intended hardware. See [`Platform`] and [`pci::PciRoot::new`] before
//! adding a board, and [`pci::Function::registers`] and
//! [`pci::Function::start_dma`] before writing a register-level driver.

#![no_std]
#![warn(missing_docs)]
#![deny(rustdoc::broken_intra_doc_links)]

extern crate alloc;

pub mod driver;
pub mod pci;
pub mod virtio;

use core::{ops::Range, ptr::NonNull};

use kernel_interrupts::IrqSignal;
pub use virtqueue::Dma;

/// The kernel's PCI configuration, mapping, DMA and interrupt facilities.
///
/// A platform backs every function on its [`pci::PciRoot`]. The architecture
/// owns the configuration mechanism and interrupt controller. Drivers request
/// register mappings and interrupt messages through [`pci::Function`].
///
/// # Safety
///
/// - Configuration accesses must reach only the named function and register,
///   even when processors share a configuration port.
/// - Successful [`map`](Self::map) results must stay mapped to exactly the
///   requested physical bytes and support volatile access for the lifetime
///   of the returned register handles.
/// - [`dma`](Self::dma) must satisfy [`Dma::new`] for every device on the
///   platform. [`dma_write_barrier`](Self::dma_write_barrier) must order DMA
///   buffer stores before subsequent device register writes.
/// - Writing the message from [`interrupt`](Self::interrupt) must only
///   raise its associated interrupt. A late message must never reach a new
///   device's signal.
pub unsafe trait Platform: Sync {
    /// Read the 32-bit configuration word containing byte `offset`.
    /// Return all ones for an absent function.
    fn config_read(&self, address: pci::Address, offset: u8) -> u32;

    /// Write the 32-bit configuration word containing byte `offset`.
    ///
    /// # Safety
    ///
    /// The caller must own the function and preserve the validity of all
    /// outstanding register handles. A write that changes address decoding,
    /// bus mastering or interrupt delivery must keep every device access
    /// within the resources assigned to this function.
    unsafe fn config_write(&self, address: pci::Address, offset: u8, value: u32);

    /// Return the CPU address of the first byte of a physical register range.
    /// Return `None` unless the entire half-open range is accessible.
    fn map(&self, physical: Range<u64>) -> Option<NonNull<u8>>;

    /// Return the allocator and address translator for device-visible memory.
    /// Allocation happens later, for example in [`Dma::buffer`].
    fn dma(&self) -> Dma;

    /// Order prior DMA buffer writes before the next device register write.
    /// The default requires a platform with ordered stores to device memory.
    fn dma_write_barrier(&self) {}

    /// Allocate a fresh interrupt. Return the message the device writes
    /// and the signal the interrupt handler raises, or `None` on exhaustion.
    fn interrupt(&self) -> Option<(pci::Message, &'static IrqSignal)>;
}

/// A clock for cooperative driver deadlines.
///
/// The kernel uses ticks of roughly 10 ms. The executor must continue to
/// poll the timer while a device is starting. A driver that spins inside a
/// single poll can prevent its own timeout from firing.
pub trait Timer {
    /// Wait for the full number of periods. Clocks with a one-shot alarm
    /// can override this to avoid waking the executor every tick.
    fn sleep(&self, periods: u64) -> impl Future<Output = ()> {
        async move {
            self.within(periods, || false).await;
        }
    }

    /// Check `done` periodically until it succeeds or the deadline expires.
    /// Return `true` on success and `false` after at least `periods` ticks
    /// without success. A driver must independently verify any hardware
    /// state required for memory safety.
    fn within(&self, periods: u64, done: impl Fn() -> bool) -> impl Future<Output = bool>;
}
