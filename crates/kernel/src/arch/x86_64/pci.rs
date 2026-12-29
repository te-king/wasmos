//! What device drivers need from the platform: PCI configuration space,
//! message signalled interrupts, and memory that devices can reach.

use core::{
    ops::Range,
    ptr::NonNull,
    sync::atomic::{AtomicU8, Ordering},
};

use driver_pci_config::ConfigPorts;
use kernel_devices::{
    Dma, Platform,
    pci::{Address, Message},
};
use kernel_interrupts::IrqSignal;
use x86_64::structures::idt::{InterruptDescriptorTable, InterruptStackFrame};

use super::int::{WakeTarget, serve};
use super::paging::is_identity_mapped;

/// This machine's PCI devices, all of which interrupt one processor.
pub struct Pci {
    pub target: WakeTarget,
    pub config: ConfigPorts,
}

// SAFETY: The configuration ports reach the function they're given. Only
// memory whose physical address is its virtual one is used, by a page table
// that nothing changes, so it's contiguous. Devices see physical addresses,
// since the kernel sets up no IOMMU, and their accesses are cache coherent.
// Each message is for a vector of its own, whose handler only raises its
// signal.
unsafe impl Platform for Pci {
    fn config_read(&self, address: Address, offset: u8) -> u32 {
        self.config.read(address, offset)
    }

    unsafe fn config_write(&self, address: Address, offset: u8, value: u32) {
        // SAFETY: The caller guarantees that this configuration write is safe.
        unsafe { self.config.write(address, offset, value) }
    }

    fn map(&self, physical: Range<u64>) -> Option<NonNull<u8>> {
        is_identity_mapped(&physical)
            .then(|| NonNull::new(physical.start as *mut u8))
            .flatten()
    }

    fn dma(&self) -> Dma {
        // SAFETY: As for the whole implementation.
        unsafe {
            Dma::new(|start, len| {
                let start = start.expose_provenance() as u64;
                let end = start.checked_add(len as u64)?;
                is_identity_mapped(&(start..end)).then_some(start)
            })
        }
    }

    fn interrupt(&self) -> Option<(Message, &'static IrqSignal)> {
        // The message has 8 bits for the processor, all ones being broadcast.
        let apic_id = u8::try_from(self.target.apic_id())
            .ok()
            .filter(|&id| id != u8::MAX)?;
        let vector = allocate(&NEXT)?;
        let message = Message {
            address: 0xFEE0_0000 | (u64::from(apic_id) << 12),
            data: u32::from(vector),
        };
        Some((message, signal(vector)))
    }
}

const VECTORS: Range<u8> = 48..64;
const COUNT: usize = (VECTORS.end - VECTORS.start) as usize;
const _: () = assert!(VECTORS.start >= 32 && COUNT > 0);
static NEXT: AtomicU8 = AtomicU8::new(VECTORS.start);
static SIGNALS: [IrqSignal; COUNT] = [const { IrqSignal::new() }; COUNT];

/// Never reuse a vector. A late MSI must still reach its original signal.
fn allocate(next: &AtomicU8) -> Option<u8> {
    next.try_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
        (v < VECTORS.end).then(|| v + 1)
    })
    .ok()
}

fn signal(vector: u8) -> &'static IrqSignal {
    &SIGNALS[usize::from(vector - VECTORS.start)]
}

/// Install only the device gates. The crate supplies the interrupt ABI stubs.
pub fn install_gates(idt: &mut InterruptDescriptorTable) {
    fn dispatch(_: InterruptStackFrame, vector: u8, _: Option<u64>) {
        // SAFETY: These gates only handle device interrupts from the local APIC.
        unsafe { serve(|_| signal(vector).raise()) };
    }
    x86_64::set_general_handler!(idt, dispatch, VECTORS);
}

#[test]
fn gates_cover_only_device_vectors() {
    let mut idt = InterruptDescriptorTable::new();
    install_gates(&mut idt);
    for vector in 32..=u8::MAX {
        assert_eq!(
            idt[vector].handler_addr().as_u64() != 0,
            (48..64).contains(&vector),
            "vector {vector}"
        );
    }
}

#[test]
fn each_vector_gets_a_distinct_signal_and_exhaustion_is_permanent() {
    let next = AtomicU8::new(VECTORS.start);
    for (index, expected) in (48..64).enumerate() {
        let vector = allocate(&next).unwrap();
        assert_eq!(vector, expected);
        assert!(core::ptr::eq(signal(vector), &SIGNALS[index]));
    }
    assert_eq!(allocate(&next), None);
    assert_eq!(allocate(&next), None);
}
