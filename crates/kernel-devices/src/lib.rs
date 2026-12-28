//! What device drivers are built on: finding and claiming PCI devices, their
//! registers and interrupts, and setting up virtio ones.
//!
//! Drivers are crates of their own that depend on this one and never on the
//! kernel, so a build can pick the drivers it links. The kernel provides what
//! they need from it: a [`Platform`] and a [`Timer`].

#![no_std]

extern crate alloc;

pub mod driver;
pub mod pci;
pub mod virtio;

use core::{ops::Range, ptr::NonNull};

use kernel_interrupts::IrqSignal;
pub use virtqueue::Dma;

/// The machine that devices are part of, as the kernel provides it.
///
/// # Safety
/// Drivers' memory safety rests on these answers:
/// - Configuration accesses reach the function they name, and nothing else.
/// - What `map` returns stays mapped to exactly the addresses asked for, and
///   is valid for volatile access.
/// - Every device here can reach the memory `dma` gives.
/// - After `dma_write_barrier`, device writes cannot overtake DMA buffer stores.
/// - Writing an interrupt's message only raises that interrupt.
pub unsafe trait Platform: Sync {
    /// Reads the 32-bit configuration register at `offset`, rounded down to
    /// a multiple of 4. It's all ones if there's no such function.
    fn config_read(&self, address: pci::Address, offset: u8) -> u32;

    /// Writes the 32-bit configuration register at `offset`, rounded down to
    /// a multiple of 4.
    ///
    /// # Safety
    /// Configuration registers decide where a function appears in memory and
    /// whether it can access memory itself, so the caller answers for both.
    unsafe fn config_write(&self, address: pci::Address, offset: u8, value: u32);

    /// Where the kernel can access a device's memory at these physical
    /// addresses, if it can.
    fn map(&self, physical: Range<u64>) -> Option<NonNull<u8>>;

    /// Allocates memory that devices can reach.
    fn dma(&self) -> Dma;

    /// Order prior DMA buffer writes before the next device register write.
    /// The default requires a platform with ordered stores to device memory.
    fn dma_write_barrier(&self) {}

    /// An interrupt that no device has had before: the message that raises
    /// it, and the signal it raises. `None` if there are none left.
    fn interrupt(&self) -> Option<(pci::Message, &'static IrqSignal)>;
}

/// The kernel's timer.
pub trait Timer {
    /// Wait for the full number of periods. Clocks with a one-shot alarm
    /// can override this to avoid waking the executor every tick.
    fn sleep(&self, periods: u64) -> impl Future<Output = ()> {
        async move {
            self.within(periods, || false).await;
        }
    }

    /// Waits for `done` to return true, checking it regularly. Returns false
    /// if it still hasn't after at least `periods` timer periods, each about
    /// 10 ms.
    fn within(&self, periods: u64, done: impl Fn() -> bool) -> impl Future<Output = bool>;
}
