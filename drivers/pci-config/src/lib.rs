//! PCI configuration through legacy x86 ports or a memory-mapped ECAM window.
#![no_std]

#[cfg(target_arch = "x86_64")]
mod ports;
#[cfg(target_arch = "x86_64")]
pub use ports::ConfigPorts;

use core::ops::{Range, RangeInclusive};
use pci_types::PciAddress;

/// A segment-zero ECAM description. The MCFG base corresponds to bus zero,
/// even when the first bus exposed by this bridge is nonzero.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ecam {
    base: usize,
    first: u8,
    last: u8,
}

impl Ecam {
    const BUS_SIZE: usize = 1 << 20;

    /// Validate the physical layout without accessing the device.
    pub fn new(base: usize, first: u8, last: u8) -> Option<Self> {
        if base == 0 || !base.is_multiple_of(Self::BUS_SIZE) || first > last {
            return None;
        }
        base.checked_add((usize::from(last) + 1) * Self::BUS_SIZE)?;
        Some(Self { base, first, last })
    }

    pub fn buses(&self) -> RangeInclusive<u8> {
        self.first..=self.last
    }

    /// Only the bytes that firmware assigned to this bridge.
    pub fn range(&self) -> Range<usize> {
        let start = self.base + usize::from(self.first) * Self::BUS_SIZE;
        let end = self.base + (usize::from(self.last) + 1) * Self::BUS_SIZE;
        start..end
    }

    fn register(&self, address: PciAddress, offset: u8) -> Option<usize> {
        if address.segment() != 0 || !self.buses().contains(&address.bus()) {
            return None;
        }
        // One MiB per bus, 32 KiB per slot and 4 KiB per function.
        Some(
            self.base
                + (usize::from(address.bus()) << 20)
                + (usize::from(address.device()) << 15)
                + (usize::from(address.function()) << 12)
                + usize::from(offset & !3),
        )
    }

    /// Write the containing dword. Out-of-range probes are ignored.
    ///
    /// # Safety
    /// The caller owns the identity-mapped, writable ECAM window and
    /// guarantees the write preserves device ownership, DMA and BAR safety.
    pub unsafe fn write(&self, address: PciAddress, offset: u8, value: u32) {
        if let Some(register) = self.register(address, offset) {
            // SAFETY: register bounds the aligned dword to the caller's mapping.
            unsafe { (register as *mut u32).write_volatile(value.to_le()) };
        }
    }

    /// Read the containing dword of conventional configuration space.
    /// Unsupported segments and buses behave like absent functions.
    ///
    /// # Safety
    /// The caller must own this ECAM window and keep its entire range
    /// identity-mapped as readable device memory while the reader is used.
    /// The host must support aligned 32-bit reads, including absent slots.
    pub unsafe fn reader(&self) -> impl Fn(PciAddress, u8) -> u32 + Copy + '_ {
        move |address, offset| {
            let Some(register) = self.register(address, offset) else {
                return u32::MAX;
            };
            // SAFETY: The validated bus bounds and PciAddress field widths
            // keep this aligned dword inside the caller's ECAM mapping.
            u32::from_le(unsafe { (register as *const u32).read_volatile() })
        }
    }
}

#[test]
fn ecam_buses_are_absolute_and_cannot_alias_another_window() {
    let window = Ecam::new(0x40_1000_0000, 0x42, 0x43).unwrap();
    assert_eq!(window.range(), 0x40_1420_0000..0x40_1440_0000);
    let at = |segment, bus| window.register(PciAddress::new(segment, bus, 0, 0), 0);
    assert_eq!(at(0, 0x42), Some(0x40_1420_0000));
    assert_eq!(at(0, 0x43), Some(0x40_1430_0000));
    assert_eq!(at(0, 0x41), None);
    assert_eq!(at(0, 0x44), None);
    assert_eq!(at(1, 0x42), None);
}

#[test]
fn slots_functions_and_dwords_have_distinct_offsets() {
    let window = Ecam::new(0x8000_0000, 0, 255).unwrap();
    for offset in 0x10..=0x13 {
        assert_eq!(
            window.register(PciAddress::new(0, 0, 1, 2), offset),
            Some(0x8000_a010)
        );
    }
    assert_eq!(
        window.register(PciAddress::new(0, 255, 31, 7), 255),
        Some(0x8fff_f0fc)
    );
}

#[test]
fn invalid_windows_are_rejected_before_access() {
    assert!(Ecam::new(0, 0, 0).is_none());
    assert!(Ecam::new(0x1000, 0, 255).is_none());
    assert!(Ecam::new(0xe000_0000, 8, 7).is_none());
    assert!(Ecam::new(usize::MAX << 20, 0, 255).is_none());
}

#[test]
fn ecam_reads_and_writes_only_the_selected_dword() {
    extern crate alloc;
    // Align a single fake bus inside an ordinary allocation.
    let mut memory = alloc::vec![0u32; 2 * Ecam::BUS_SIZE / size_of::<u32>()];
    let start = memory.as_ptr().addr();
    let base = start.next_multiple_of(Ecam::BUS_SIZE);
    memory[(base - start + 0x8000) / 4] = 0x1044_1af4u32.to_le();
    memory.as_mut_ptr().expose_provenance();
    let window = Ecam::new(base, 0, 0).unwrap();
    // SAFETY: The allocation is initialized and kept live and exclusive
    // until the last read. Its aligned subrange emulates the whole bus.
    let read = unsafe { window.reader() };
    assert_eq!(read(PciAddress::new(0, 0, 1, 0), 3), 0x1044_1af4);
    assert_eq!(read(PciAddress::new(0, 1, 1, 0), 0), u32::MAX);
    assert_eq!(read(PciAddress::new(1, 0, 1, 0), 0), u32::MAX);
    let address = PciAddress::new(0, 0, 1, 0);
    // SAFETY: The fake bus has no side effects and we own the allocation.
    unsafe {
        window.write(address, 7, 0x1234_5678);
        window.write(PciAddress::new(1, 0, 1, 0), 4, 0);
        window.write(PciAddress::new(0, 1, 1, 0), 4, 0);
    }
    assert_eq!(read(address, 4), 0x1234_5678);
    assert_eq!(read(address, 0), 0x1044_1af4);
}
