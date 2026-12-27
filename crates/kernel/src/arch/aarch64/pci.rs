//! QEMU virt's coherent PCI host. The BSP owns the GIC and delivers each
//! allocated MSI-X message to one signal for the rest of the boot.

mod mapping;

use aarch64_cpu::{
    asm::barrier,
    registers::{CurrentEL, PAR_EL1, Read},
};
use alloc::boxed::Box;
use arm_gic::{IntId, Trigger, gicv2::GicV2};
use core::{
    arch::asm,
    ops::Range,
    ptr::NonNull,
    sync::atomic::{AtomicUsize, Ordering},
};
use driver_pci_config::Ecam;
use kernel_devices::{
    Dma, Platform,
    pci::{self, Address, Message, PciRoot},
};
use kernel_interrupts::IrqSignal;

use crate::{logln, platform::MsiFrame};
use mapping::{Memory, mapped, spi_range};

fn accessible(range: Range<u64>, memory: Memory, write: bool) -> bool {
    let el = CurrentEL.read(CurrentEL::EL);
    mapped(range, memory, |page| {
        // SAFETY: Probe the current translation regime without accessing
        // the address. IRQs stay masked so nobody can overwrite PAR_EL1.
        unsafe {
            match (el, write) {
                (1, false) => {
                    asm!("at s1e1r, {}", "isb", in(reg) page, options(nostack, preserves_flags))
                }
                (1, true) => {
                    asm!("at s1e1w, {}", "isb", in(reg) page, options(nostack, preserves_flags))
                }
                (2, false) => {
                    asm!("at s1e2r, {}", "isb", in(reg) page, options(nostack, preserves_flags))
                }
                (2, true) => {
                    asm!("at s1e2w, {}", "isb", in(reg) page, options(nostack, preserves_flags))
                }
                _ => return 1,
            }
        }
        PAR_EL1.get()
    })
}

const VECTORS: usize = 16;
static SIGNALS: [IrqSignal; VECTORS] = [const { IrqSignal::new() }; VECTORS];

pub(super) struct Pci {
    ecam: Ecam,
    doorbell: u64,
    ids: Range<u32>,
    used: AtomicUsize,
}

impl Pci {
    /// # Safety
    /// The sole BSP owns the host and GIC after firmware exit. Firmware
    /// describes the actual ECAM and MSI frame and has placed all BARs.
    /// Only pass a frame for a coherent virt host with direct DMA.
    /// Hosts behind an IOMMU can only be scanned read-only.
    pub(super) unsafe fn open(
        ecam: Option<Ecam>,
        frame: Option<MsiFrame>,
        gic: &mut GicV2<'_>,
    ) -> Option<(&'static Self, PciRoot)> {
        let Some(ecam) = ecam else {
            logln!("pci: no ECAM window");
            return None;
        };
        let window = ecam.range().start as u64..ecam.range().end as u64;
        if !accessible(window.clone(), Memory::Device, false) {
            logln!("pci: skipping ECAM without a readable identity-mapped device window");
            return None;
        }
        let route = frame
            .filter(|_| accessible(window, Memory::Device, true))
            // SAFETY: Firmware identifies the frame and we own the GIC.
            .and_then(|frame| unsafe { enable_msi(frame, gic) });
        let Some((doorbell, ids)) = route else {
            logln!("pci: driver requirements unavailable, scanning read-only");
            // SAFETY: The entire window is readable. No drivers can claim it.
            for id in pci::scan(ecam.buses(), unsafe { ecam.reader() }) {
                logln!("pci: {id}");
            }
            return None;
        };
        logln!(
            "pci: GICv2m at {doorbell:#x}, SPIs {}-{}",
            ids.start,
            ids.end - 1
        );
        let host = Box::leak(Box::new(Self {
            ecam,
            doorbell,
            ids,
            used: AtomicUsize::new(0),
        }));
        // SAFETY: This is the sole root for the firmware-assigned devices.
        let root = unsafe { PciRoot::new(host) };
        Some((host, root))
    }

    pub(super) fn signal(&self, id: IntId) -> Option<&'static IrqSignal> {
        let index = u32::from(id).checked_sub(self.ids.start)? as usize;
        (index < self.used.load(Ordering::Acquire)).then(|| &SIGNALS[index])
    }
}

/// # Safety
/// Firmware must identify the actual GICv2m frame for this distributor.
unsafe fn enable_msi(frame: MsiFrame, gic: &mut GicV2<'_>) -> Option<(u64, Range<u32>)> {
    let base = frame.registers.base().addr().get() as u64;
    if !accessible(base..base + 4096, Memory::Device, false) {
        return None;
    }
    let typer = || {
        // SAFETY: MSI_TYPER is an aligned word in the frame checked above.
        unsafe { ((base + 8) as *const u32).read_volatile() }
    };
    let mut ids = spi_range(typer, frame.spi_override, gic.typer().num_irqs())?;
    ids.end = ids.end.min(ids.start + VECTORS as u32);
    let target = gic.current_cpu_target();
    for raw in ids.clone() {
        let id = IntId::spi(raw - 32);
        gic.set_trigger(id, Trigger::Edge);
        gic.set_targets(id, target);
        gic.set_interrupt_priority(id, 0xa0);
        if gic.enable_interrupt(id, true).is_err() {
            for enabled in ids.start..raw {
                let _ = gic.enable_interrupt(IntId::spi(enabled - 32), false);
            }
            return None;
        }
    }
    Some((base + 0x40, ids)) // MSI_SETSPI_NS
}

// SAFETY: open checks both ECAM permissions and reserves the SPI range.
// The firmware mappings remain fixed. BARs are device memory and the
// coherent virt host sees the same contiguous RAM as the CPU.
unsafe impl Platform for Pci {
    fn config_read(&self, address: Address, offset: u8) -> u32 {
        // SAFETY: open checked the entire ECAM window for reads.
        let value = unsafe { self.ecam.reader() }(address, offset);
        barrier::dmb(barrier::SY);
        value
    }

    unsafe fn config_write(&self, address: Address, offset: u8, value: u32) {
        barrier::dmb(barrier::SY);
        // SAFETY: open checked the mapping. The caller supplies a safe write.
        unsafe { self.ecam.write(address, offset, value) };
        barrier::dmb(barrier::SY);
    }

    fn map(&self, physical: Range<u64>) -> Option<NonNull<u8>> {
        accessible(physical.clone(), Memory::Device, true)
            .then(|| NonNull::new(physical.start as *mut u8))
            .flatten()
    }

    fn dma(&self) -> Dma {
        // SAFETY: The caller of open guarantees coherent identity DMA.
        // Check every page of the allocation before publishing its address.
        unsafe {
            Dma::new(|ptr, len| {
                let start = ptr.expose_provenance() as u64;
                let end = start.checked_add(len as u64)?;
                accessible(start..end, Memory::Ram, true).then_some(start)
            })
        }
    }

    fn dma_write_barrier(&self) {
        barrier::dmb(barrier::OSHST);
    }

    fn interrupt(&self) -> Option<(Message, &'static IrqSignal)> {
        // Never reuse a vector: even a late MSI must reach the original signal.
        let index = self
            .used
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < self.ids.len()).then_some(n + 1)
            })
            .ok()?;
        Some((
            Message {
                address: self.doorbell,
                data: self.ids.start + index as u32,
            },
            &SIGNALS[index],
        ))
    }
}
