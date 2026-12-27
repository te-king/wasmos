//! QEMU virt with the GICv2 memory map.

use core::{num::NonZeroUsize, ptr::NonNull};

/// A register bank base. Alignment alone says nothing about mapping or
/// ownership, which the architecture must establish before any access.
#[derive(Clone, Copy)]
pub(crate) struct Mmio(NonZeroUsize);

impl Mmio {
    const fn new(base: usize) -> Option<Self> {
        match NonZeroUsize::new(base) {
            Some(addr) if base.is_multiple_of(uefi::boot::PAGE_SIZE) => Some(Self(addr)),
            _ => None,
        }
    }

    /// Both targets retain the identity mapping installed by firmware.
    pub(crate) fn base(self) -> NonNull<u8> {
        NonNull::with_exposed_provenance(self.0)
    }
}

pub(crate) struct Virt {
    pub pl011: Mmio,
    pub gic_distributor: Mmio,
    pub gic_cpu_interface: Mmio,
    /// PPI index, relative to the start of the private peripheral range.
    pub virtual_timer_ppi: u32,
}

impl Virt {
    pub(super) const DEFAULT: Self = Self {
        pl011: Mmio::new(0x0900_0000).unwrap(),
        gic_distributor: Mmio::new(0x0800_0000).unwrap(),
        gic_cpu_interface: Mmio::new(0x0801_0000).unwrap(),
        virtual_timer_ppi: 11,
    };
}

#[test]
fn register_banks_must_be_nonzero_and_page_aligned() {
    assert!(Mmio::new(0).is_none());
    assert!(Mmio::new(0x1004).is_none());
    assert_eq!(
        Mmio::new(0x1_0000_0000).unwrap().base().addr().get(),
        0x1_0000_0000
    );
}

#[test]
fn virt_uses_the_gicv2_layout_and_virtual_timer() {
    assert_eq!(Virt::DEFAULT.pl011.base().addr().get(), 0x0900_0000);
    assert_eq!(
        Virt::DEFAULT.gic_distributor.base().addr().get(),
        0x0800_0000
    );
    assert_eq!(
        Virt::DEFAULT.gic_cpu_interface.base().addr().get(),
        0x0801_0000
    );
    assert_eq!(Virt::DEFAULT.virtual_timer_ppi + 16, 27);
}
