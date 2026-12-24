//! What PCI devices need from the platform: configuration space, message
//! signalled interrupts, and memory they can reach.

use core::sync::atomic::{AtomicUsize, Ordering};

use kernel_interrupts::IrqSignal;
use x86_64::{
    VirtAddr,
    instructions::port::Port,
    registers::control::{Cr3, Cr4, Cr4Flags},
    structures::idt::{InterruptDescriptorTable, InterruptStackFrame},
};

use super::{
    exception,
    int::{WakeTarget, serve},
};
use crate::{
    pci::{Address, Message},
    sync::IrqMutex,
};

/// The right to look for PCI devices. The boot sequence makes only one, so
/// each device is only found once.
pub struct PciRoot(InterruptTarget);

/// The processor that a device's interrupts go to.
#[derive(Clone, Copy)]
pub struct InterruptTarget(WakeTarget);

impl PciRoot {
    /// Devices found through this will interrupt `target`.
    pub(super) fn new(target: WakeTarget) -> Self {
        PciRoot(InterruptTarget(target))
    }

    /// Where the devices' interrupts go.
    pub fn interrupt_target(&self) -> InterruptTarget {
        self.0
    }
}

/// The ports that reach configuration space: the first selects a register,
/// and the second then accesses it, so the pair has to be used together.
static CONFIG_PORTS: IrqMutex<(Port<u32>, Port<u32>)> =
    IrqMutex::new((Port::new(0xCF8), Port::new(0xCFC)));

/// What selects the register at `offset`, rounded down to a multiple of 4.
fn selector(address: Address, offset: u8) -> u32 {
    (1 << 31)
        | (u32::from(address.bus) << 16)
        | (u32::from(address.device) << 11)
        | (u32::from(address.function) << 8)
        | u32::from(offset & !3)
}

/// Reads the 32-bit configuration register at `offset`, rounded down to a
/// multiple of 4. It's all ones if there's no such device.
pub fn config_read(address: Address, offset: u8) -> u32 {
    // SAFETY: These are the standard configuration ports, and reading a
    // configuration register has no effect on memory.
    CONFIG_PORTS.with(|(select, data)| unsafe {
        select.write(selector(address, offset));
        data.read()
    })
}

/// Writes the 32-bit configuration register at `offset`, rounded down to a
/// multiple of 4.
///
/// # Safety
/// Configuration registers decide where a device appears in memory and
/// whether it can access memory itself, so the caller answers for both.
pub unsafe fn config_write(address: Address, offset: u8, value: u32) {
    // SAFETY: These are the standard configuration ports, and the caller
    // answers for what the write does.
    CONFIG_PORTS.with(|(select, data)| unsafe {
        select.write(selector(address, offset));
        data.write(value);
    });
}

/// The first interrupt vector for devices.
const FIRST_VECTOR: u8 = 48;
/// How many vectors devices can have.
const VECTORS: usize = 16;

/// Raised by each vector's handler.
static SIGNALS: [IrqSignal; VECTORS] = [const { IrqSignal::new() }; VECTORS];
/// How many vectors have been given out.
static USED: AtomicUsize = AtomicUsize::new(0);

/// An interrupt for one device: the message that raises it, and the signal
/// it raises. `None` if they've run out, or `target` can't be addressed by a
/// message.
///
/// It's never taken back, so a late interrupt from a stopped device can't
/// reach another device's driver.
pub fn device_interrupt(target: InterruptTarget) -> Option<(Message, &'static IrqSignal)> {
    // The message has 8 bits for the processor, all ones being broadcast.
    let apic_id = u8::try_from(target.0.apic_id())
        .ok()
        .filter(|&id| id != u8::MAX)?;
    let index = USED
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
            (used < VECTORS).then_some(used + 1)
        })
        .ok()?;
    let message = Message {
        address: 0xFEE0_0000 | (u64::from(apic_id) << 12),
        data: u32::from(FIRST_VECTOR) + index as u32,
    };
    Some((message, &SIGNALS[index]))
}

extern "x86-interrupt" fn device_handler<const INDEX: usize>(_stack_frame: InterruptStackFrame) {
    // SAFETY: This is a device vector's handler, and the local APIC delivers
    // it.
    unsafe { serve(|ctx| SIGNALS[INDEX].raise(ctx)) };
}

/// Adds the devices' handlers to an interrupt table.
pub fn install_gates(idt: &mut InterruptDescriptorTable) {
    macro_rules! handlers {
        ($($index:literal)*) => {
            [$(device_handler::<$index>),*]
        };
    }
    // The array's length checks that every vector has a handler.
    let handlers: [extern "x86-interrupt" fn(InterruptStackFrame); VECTORS] =
        handlers!(0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15);
    for (vector, handler) in (FIRST_VECTOR..).zip(handlers) {
        exception::gate(&mut idt[vector], handler);
    }
}

/// Whether `len` bytes of physical memory from `start` are mapped at the
/// same virtual addresses, as they should be by the firmware's page tables.
pub fn is_identity_mapped(start: u64, len: usize) -> bool {
    let Some(end) = start.checked_add(len as u64) else {
        return false;
    };
    let mut address = start;
    while address < end {
        match translate(address) {
            Some((physical, page_size)) if physical == address => {
                address = (address & !(page_size - 1)) + page_size;
            }
            _ => return false,
        }
    }
    true
}

/// The physical address that `address` is mapped to, and the size of the
/// page it's in.
fn translate(address: u64) -> Option<(u64, u64)> {
    const PRESENT: u64 = 1;
    const LARGE: u64 = 1 << 7;
    const FRAME: u64 = 0x000F_FFFF_FFFF_F000;

    VirtAddr::try_new(address).ok()?;
    let levels = if Cr4::read().contains(Cr4Flags::L5_PAGING) {
        5
    } else {
        4
    };
    let mut table = Cr3::read_raw().0.start_address().as_u64();
    for level in (0..levels).rev() {
        let shift = 12 + 9 * level;
        let index = (address >> shift) & 0x1FF;
        // SAFETY: `table` is one of the live page tables, which the firmware
        // identity maps and nothing changes. The processor may set their
        // accessed and dirty bits, hence the volatile read.
        let entry = unsafe { ((table + index * 8) as *const u64).read_volatile() };
        if entry & PRESENT == 0 {
            return None;
        }
        if level == 0 || (level <= 2 && entry & LARGE != 0) {
            let page_size = 1 << shift;
            let page = entry & FRAME & !(page_size - 1);
            return Some((page | (address & (page_size - 1)), page_size));
        }
        table = entry & FRAME;
    }
    None
}
