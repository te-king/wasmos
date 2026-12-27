//! PCI configuration mechanism #1 on x86_64.
#![no_std]
#![cfg(target_arch = "x86_64")]

use kernel_interrupts::IrqMutex;
use pci_types::PciAddress;
use x86_64::instructions::port::Port;

/// The address and data ports form a single transaction. A caller on a
/// different CPU must never change the selector between the two accesses.
pub struct ConfigPorts(IrqMutex<(Port<u32>, Port<u32>)>);

impl ConfigPorts {
    /// # Safety
    /// The caller owns the standard configuration ports (0xcf8 and 0xcfc)
    /// exclusively, and has permission to use them on every calling CPU.
    pub unsafe fn open() -> Self {
        Self(IrqMutex::new((Port::new(0xcf8), Port::new(0xcfc))))
    }

    /// Read the containing dword. Missing functions and unsupported
    /// segments read as all ones.
    pub fn read(&self, address: PciAddress, offset: u8) -> u32 {
        let Some(register) = selector(address, offset) else {
            return u32::MAX;
        };
        // SAFETY: open guarantees port ownership and access. The lock
        // keeps the selector stable until the read completes.
        self.0.with(|(select, data)| unsafe {
            select.write(register);
            data.read()
        })
    }

    /// Write the containing dword. Ignore unsupported segments.
    ///
    /// # Safety
    /// The caller must ensure the write preserves device ownership, BAR
    /// mappings and DMA safety.
    pub unsafe fn write(&self, address: PciAddress, offset: u8, value: u32) {
        let Some(register) = selector(address, offset) else {
            return;
        };
        // SAFETY: As for read. The caller also guarantees the effects
        // of the configuration change are safe.
        self.0.with(|(select, data)| unsafe {
            select.write(register);
            data.write(value);
        });
    }
}

/// What selects the register at `offset`, rounded down to a multiple of 4.
fn selector(address: PciAddress, offset: u8) -> Option<u32> {
    // The legacy ports can only address segment zero. Other segments
    // must never alias a function on the same bus in segment zero.
    if address.segment() != 0 {
        return None;
    }
    Some(
        (1 << 31)
            | (u32::from(address.bus()) << 16)
            | (u32::from(address.device()) << 11)
            | (u32::from(address.function()) << 8)
            | u32::from(offset & !3),
    )
}

#[test]
fn selects_segment_zero_and_rounds_down_to_a_dword() {
    assert_eq!(selector(PciAddress::new(0, 0, 0, 0), 0), Some(0x8000_0000));
    for offset in 0x10..=0x13 {
        assert_eq!(
            selector(PciAddress::new(0, 0x42, 4, 3), offset),
            Some(0x8042_2310)
        );
    }
    assert_eq!(
        selector(PciAddress::new(0, 255, 31, 7), 255),
        Some(0x80ff_fffc)
    );
}

#[test]
fn another_segment_cannot_alias_segment_zero() {
    assert_eq!(selector(PciAddress::new(1, 0, 0, 0), 0), None);
}
