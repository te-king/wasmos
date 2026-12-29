//! QEMU virt with the GICv2 memory map.

use alloc::vec::Vec;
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

/// Why a readable PCI window cannot be used to claim devices.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum ReadOnlyReason {
    #[error("coherent direct DMA unavailable")]
    Dma,
    #[error("no GICv2m frame")]
    NoFrame,
    #[error("unsupported MSI routing")]
    Routing,
    #[error("ECAM is not writable")]
    Ecam,
    #[error("GICv2m setup failed")]
    Controller,
}

/// GICv2m MSI frame. MADT may override the SPI range in MSI_TYPER.
#[derive(Clone, Copy)]
pub(crate) struct MsiFrame {
    pub registers: Mmio,
    pub spi_override: Option<(u16, u16)>,
}

/// MPIDR affinity bits accepted by PSCI CPU_ON. QEMU virt with GICv2
/// supports up to eight CPUs. Keep firmware order for secondary CPUs.
pub(crate) const AFFINITY: u64 = 0xff_00ff_ffff;

#[derive(Default)]
pub(crate) struct Processors(Vec<u64>);

impl Processors {
    pub(super) fn add(&mut self, affinity: u64) -> Option<()> {
        if affinity & !AFFINITY != 0 || self.0.len() >= 8 || self.0.contains(&affinity) {
            return None;
        }
        self.0.push(affinity);
        Some(())
    }

    pub(crate) fn secondaries(&self, bsp: u64) -> Vec<u64> {
        if !self.0.contains(&bsp) {
            return Vec::new();
        }
        self.0.iter().copied().filter(|&a| a != bsp).collect()
    }
}

/// GICv2 shared peripheral IDs, excluding the special interrupt IDs.
pub(crate) const SPIS: core::ops::Range<u32> = 32..1020;

/// Absolute SPI decoded from SPCR or the PL011 device tree node.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct UartRoute(u32);

impl UartRoute {
    pub(super) fn new(id: u32) -> Option<Self> {
        SPIS.contains(&id).then_some(Self(id))
    }

    /// Convert to a relative SPI only after checking the live distributor.
    pub(crate) fn spi(self, count: u32, reserved: impl FnOnce(u32) -> bool) -> Option<u32> {
        (self.0 < count && !reserved(self.0)).then_some(self.0 - SPIS.start)
    }
}

pub(crate) struct Virt {
    pub processors: Processors,
    pub pci_route: Result<MsiFrame, ReadOnlyReason>,
    pub pl011: Mmio,
    pub uart_irq: Option<UartRoute>,
    pub gic_distributor: Mmio,
    pub gic_cpu_interface: Mmio,
    /// PPI index, relative to the start of the private peripheral range.
    pub virtual_timer_ppi: u32,
}

impl Virt {
    pub(super) const DEFAULT: Self = Self {
        processors: Processors(Vec::new()),
        pci_route: Err(ReadOnlyReason::NoFrame),
        uart_irq: None,
        pl011: Mmio::new(0x0900_0000).unwrap(),
        gic_distributor: Mmio::new(0x0800_0000).unwrap(),
        gic_cpu_interface: Mmio::new(0x0801_0000).unwrap(),
        virtual_timer_ppi: 11,
    };

    // QEMU virt's low peripheral window is below RAM. Firmware describes
    // the devices within it. Never turn a RAM address into a register bank.
    pub(super) fn new(uart: usize, distributor: usize, cpu: usize, ppi: u32) -> Option<Self> {
        let banks = [uart, distributor, cpu];
        // GICC_DIR lies on the second page of the CPU interface.
        let cpu_pages = cpu..cpu.checked_add(8192)?;
        if ppi >= 16
            || !banks.iter().all(|a| (0x0800_0000..0x1000_0000).contains(a))
            || uart == distributor
            || cpu_pages.end > 0x1000_0000
            || cpu_pages.contains(&uart)
            || cpu_pages.contains(&distributor)
        {
            return None;
        }
        Some(Self {
            processors: Processors(Vec::new()),
            pci_route: Err(ReadOnlyReason::NoFrame),
            uart_irq: None,
            pl011: Mmio::new(uart)?,
            gic_distributor: Mmio::new(distributor)?,
            gic_cpu_interface: Mmio::new(cpu)?,
            virtual_timer_ppi: ppi,
        })
    }

    // Optional interrupt routing must never alias an early boot device.
    pub(super) fn msi_frame(
        &self,
        base: usize,
        spi_override: Option<(u16, u16)>,
    ) -> Option<MsiFrame> {
        let cpu = self.gic_cpu_interface.0.get();
        if !(0x0800_0000..0x1000_0000).contains(&base)
            || base == self.pl011.0.get()
            || base == self.gic_distributor.0.get()
            || (cpu..cpu + 8192).contains(&base)
        {
            return None;
        }
        Some(MsiFrame {
            registers: Mmio::new(base)?,
            spi_override,
        })
    }

    pub(super) fn from_acpi(tables: &super::acpi::Acpi<'_>) -> Option<Self> {
        use super::acpi::{address, walk_madt, word};
        use ::acpi::sdt::{
            fadt::Fadt,
            madt::{GicMsiFrameEntry, GiccEntry, GicdEntry},
            spcr::{Spcr, SpcrInterfaceType, SpcrInterruptType},
        };
        use core::mem::{offset_of, size_of};

        let (SpcrInterfaceType::ArmPL011, 0, uart) = tables.console()? else {
            return None;
        };
        // ACPI GTDT, Virtual Timer GSIV. GIC private interrupts start at 16.
        let ppi = word(tables.gtdt?, 64)?.checked_sub(16)?;
        let (mut cpu, mut distributor) = (None, None);
        let mut frame = None;
        // FADT Arm boot flags 0 and 1 specify PSCI via HVC. The
        // bundled virt machine runs at EL1 and uses this conduit.
        let mut processors = tables
            .fadt
            .and_then(|fadt| {
                fadt.get(offset_of!(Fadt, arm_boot_arch)..)?
                    .first_chunk::<2>()
            })
            .filter(|flags| flags[0] & 3 == 3)
            .map(|_| Processors::default());
        walk_madt(tables.madt?, |entry| {
            match entry[0] {
                11 if word(entry, offset_of!(GiccEntry, flags))? & 1 != 0 => {
                    processors = processors.take().and_then(|mut list| {
                        list.add(address(entry, offset_of!(GiccEntry, mpidr))? as u64)?;
                        Some(list)
                    });
                    cpu = Some(address(
                        entry,
                        offset_of!(GiccEntry, gic_registers_address),
                    )?);
                }
                12 if *entry.get(offset_of!(GicdEntry, gic_version))? == 2 => {
                    distributor = Some(address(
                        entry,
                        offset_of!(GicdEntry, physical_base_address),
                    )?);
                }
                13 if entry.len() >= size_of::<GicMsiFrameEntry>() => {
                    let base = address(entry, offset_of!(GicMsiFrameEntry, physical_base_address))?;
                    let flags = word(entry, offset_of!(GicMsiFrameEntry, flags))?;
                    let range = word(entry, offset_of!(GicMsiFrameEntry, spi_count))?;
                    frame = Some((
                        base,
                        (flags & 1 != 0).then_some(((range >> 16) as u16, range as u16)),
                    ));
                }
                _ => {}
            }
            Some(())
        })?;
        let mut board = Self::new(uart, distributor?, cpu?, ppi)?;
        board.uart_irq = tables.spcr.and_then(|data| {
            if *data.get(offset_of!(Spcr, interrupt_type))? != SpcrInterruptType::ARMH_GIC.bits() {
                return None;
            }
            UartRoute::new(word(data, offset_of!(Spcr, global_system_interrupt))?)
        });
        board.processors = processors.unwrap_or_default();
        board.pci_route = if tables.unsupported_dma {
            Err(ReadOnlyReason::Dma)
        } else if let Some((base, range)) = frame {
            board.msi_frame(base, range).ok_or(ReadOnlyReason::Routing)
        } else {
            Err(ReadOnlyReason::NoFrame)
        };
        Some(board)
    }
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
