use core::{
    arch::x86_64::__cpuid,
    sync::atomic::{Ordering, fence},
};

use kernel_interrupts::{IrqContext, handle};
use spin::LazyLock;
use x2apic::lapic::{LocalApic, LocalApicBuilder, xapic_base};
use x86_64::{
    instructions::port::Port,
    registers::segmentation::{CS, Segment},
    structures::idt::{InterruptDescriptorTable, InterruptStackFrame},
};

use super::{
    cpu::{CpuId, Local},
    exception, gdt, pci,
};
use crate::logln;

/// The local APIC's interrupts, by vector.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
enum InterruptIndex {
    Timer = 32,
    Error = 33,
    Spurious = 34,
    /// Sent by another processor to end this one's halt (see [`wake`]).
    Wake = 35,
    Serial = 36,
}

impl InterruptIndex {
    const fn vector(self) -> u8 {
        self as u8
    }
}

/// Builds a handle to the current processor's local APIC, which controls
/// interrupt handling for that processor. It belongs in the processor's
/// [`cpu::Cpu`] block.
///
/// # Safety
/// Reads the `IA32_APIC_BASE` MSR, so it must run in kernel mode on the
/// processor the handle is for.
pub unsafe fn local_apic() -> LocalApic {
    // SAFETY: The caller guarantees kernel mode on the target processor.
    let xapic_base = unsafe { xapic_base() };
    LocalApicBuilder::new()
        .timer_vector(InterruptIndex::Timer.vector().into())
        .error_vector(InterruptIndex::Error.vector().into())
        .spurious_vector(InterruptIndex::Spurious.vector().into())
        .set_xapic_base(xapic_base)
        .build()
        .unwrap()
}

/// Enables the current processor's local APIC, with its timer stopped.
///
/// # Safety
/// The interrupt table must be loaded, since interrupts can arrive as soon
/// as the APIC is enabled.
pub unsafe fn install_local_apic(local: Local) {
    // SAFETY: The caller guarantees interrupts can be handled. `enable` also
    // starts the timer, on application processors too, but only the clock's
    // processor may run it.
    local.with_lapic(|lapic| unsafe {
        lapic.enable();
        lapic.disable_timer();
    });
}

/// Starts the current processor's local APIC timer.
///
/// # Safety
/// The local APIC must be enabled, by [`install_local_apic`].
pub unsafe fn start_timer(local: Local) {
    // SAFETY: The caller guarantees the timer's interrupts can be handled.
    local.with_lapic(|lapic| unsafe { lapic.enable_timer() });
}

/// A processor's address for inter-processor interrupts, in the form that
/// x2apic's IPI functions take.
#[derive(Clone, Copy, Debug)]
pub struct IpiDestination(u32);

/// The IPI destination of the processor with local APIC ID `apic_id`, or
/// `None` if the local APIC's mode can't address it on its own.
///
/// x2apic writes the destination into the upper half of the ICR as is. That
/// is the whole field in x2APIC mode, but xAPIC mode only reads its top
/// byte, so there the ID has to be shifted into place. In either mode, the
/// all-ones ID is the broadcast address, which would send an INIT to every
/// processor, this one included.
pub fn ipi_destination(apic_id: u64) -> Option<IpiDestination> {
    if has_x2apic() {
        u32::try_from(apic_id)
            .ok()
            .filter(|&id| id != u32::MAX)
            .map(IpiDestination)
    } else {
        u8::try_from(apic_id)
            .ok()
            .filter(|&id| id != u8::MAX)
            .map(|id| IpiDestination(u32::from(id) << 24))
    }
}

/// Whether the local APIC is in x2APIC mode, which x2apic's builder picks
/// exactly when the processor supports it.
fn has_x2apic() -> bool {
    __cpuid(1).ecx & (1 << 21) != 0
}

/// A processor, as a waker running on any processor addresses it.
#[derive(Clone, Copy, Debug)]
pub struct WakeTarget {
    id: CpuId,
    apic_id: u32,
    dest: IpiDestination,
}

impl WakeTarget {
    /// The processor this runs on.
    ///
    /// # Panics
    /// If its local APIC ID is the broadcast ID. An application processor's
    /// can't be, since only addressable ones are started.
    pub fn current(local: Local) -> Self {
        // SAFETY: Reading this processor's own ID register has no effects.
        let raw = local.with_lapic(|lapic| unsafe { lapic.id() });
        // x2apic returns the ID register as is: the whole ID in x2APIC mode,
        // but in xAPIC mode the ID is its top byte.
        let apic_id = if has_x2apic() { raw } else { raw >> 24 };
        let dest = ipi_destination(apic_id.into())
            .expect("this processor's local APIC ID is the broadcast ID");
        WakeTarget {
            id: local.id(),
            apic_id,
            dest,
        }
    }

    /// The logical CPU whose executor receives this wake.
    pub(crate) fn cpu(self) -> CpuId {
        self.id
    }

    /// The processor's local APIC ID.
    pub fn apic_id(self) -> u32 {
        self.apic_id
    }
}

/// Makes sure `target` notices a wake-up. Another processor might be halted,
/// so it gets a wake-up IPI, whose arrival ends the halt; this one is
/// running already.
pub fn wake(target: WakeTarget) {
    // SAFETY: Wakers only run on processors that are online: before then, a
    // processor runs nothing that could hold one.
    let local = unsafe { Local::assume() };
    if local.id() != target.id {
        // SAFETY: The wake-up handler only acknowledges the interrupt.
        unsafe { send_ipi(local, target.dest, Ipi::Wake) };
    }
}

/// The inter-processor interrupts the kernel sends.
#[derive(Clone, Copy)]
pub enum Ipi {
    /// Resets the processor and leaves it waiting for a startup IPI.
    Init,
    /// Starts a waiting processor in real mode at the start of page
    /// `vector`.
    Startup(u8),
    /// Interrupts the processor, ending a halt.
    Wake,
}

/// Sends `ipi` to `dest`. Everything written before this call is visible to
/// `dest` when it starts.
///
/// # Safety
/// For `Init`, `dest` must not be running anything: INIT stops it wherever
/// it is. For `Startup`, the page must hold code for a starting processor.
/// `Wake` is harmless.
pub unsafe fn send_ipi(local: Local, dest: IpiDestination, ipi: Ipi) {
    // In x2APIC mode the IPI is sent by a WRMSR, which doesn't wait for
    // earlier stores (such as the startup code's data) to become visible.
    fence(Ordering::SeqCst);
    // SAFETY: The caller guarantees `ipi` is harmless to `dest`.
    local.with_lapic(|lapic| unsafe {
        match ipi {
            Ipi::Init => lapic.send_init_ipi(dest.0),
            Ipi::Startup(vector) => lapic.send_sipi(vector, dest.0),
            Ipi::Wake => lapic.send_ipi(InterruptIndex::Wake.vector(), dest.0),
        }
    });
}

/// Masks every line of the legacy 8259 PICs, which the firmware may have
/// left enabled, so that only the local APIC delivers interrupts.
///
/// # Safety
/// Writes to the PICs' I/O ports, so nothing else may be driving them.
pub unsafe fn disable_legacy_pic() {
    // SAFETY: 0x21 and 0xA1 are the PICs' data ports, where writing all ones
    // masks every line; the caller guarantees nothing else drives them.
    unsafe {
        Port::<u8>::new(0x21).write(0xFF);
        Port::<u8>::new(0xA1).write(0xFF);
    }
}

/// Every CPU loads its own GDT and TSS before using this shared table.
pub static INTERRUPT_TABLE: LazyLock<InterruptDescriptorTable> = LazyLock::new(|| {
    // set_handler_fn copies the active CS into each gate. All CPUs use the
    // same kernel selector after gdt::load_own.
    assert_eq!(CS::get_reg(), gdt::KERNEL_CODE);
    let mut idt = exception::table();
    idt[InterruptIndex::Timer.vector()].set_handler_fn(timer_handler);
    idt[InterruptIndex::Error.vector()].set_handler_fn(error_handler);
    idt[InterruptIndex::Spurious.vector()].set_handler_fn(spurious_handler);
    idt[InterruptIndex::Wake.vector()].set_handler_fn(wake_handler);
    idt[InterruptIndex::Serial.vector()].set_handler_fn(serial_handler);
    pci::install_gates(&mut idt);
    idt
});

/// Runs `body` for an interrupt that the local APIC delivered, then
/// acknowledges it.
///
/// # Safety
/// Must be called from the handler of an interrupt the local APIC has in
/// service, so not a spurious one.
pub unsafe fn serve(body: impl FnOnce(&IrqContext<'_>)) {
    let end_of_interrupt = || {
        // SAFETY: Handlers only run once the interrupt table is loaded, which
        // `init_cpu` does after `cpu::init`.
        let local = unsafe { Local::assume() };
        // SAFETY: The caller guarantees the interrupt is in service.
        local.with_lapic(|lapic| unsafe { lapic.end_of_interrupt() });
    };
    // SAFETY: The caller guarantees this is a handler, whose gate disables
    // interrupts, for an interrupt that needs acknowledging.
    unsafe { handle(end_of_interrupt, body) };
}

extern "x86-interrupt" fn timer_handler(_stack_frame: InterruptStackFrame) {
    // SAFETY: This is the timer's handler, and the local APIC delivers it.
    unsafe { serve(kernel_time::tick) };
}

extern "x86-interrupt" fn error_handler(stack_frame: InterruptStackFrame) {
    // SAFETY: This is the local APIC's error handler.
    unsafe { serve(|_| logln!("ERROR:\n{stack_frame:#?}")) };
}

extern "x86-interrupt" fn wake_handler(_stack_frame: InterruptStackFrame) {
    // Nothing else to do: returning from the interrupt ends the halt, and
    // the executor then checks what woke it.
    // SAFETY: This is the handler of an IPI the local APIC delivers.
    unsafe { serve(|_| ()) };
}

extern "x86-interrupt" fn spurious_handler(stack_frame: InterruptStackFrame) {
    // No end-of-interrupt: a spurious interrupt isn't marked in service, so
    // an EOI here would retire some other interrupt instead.
    logln!("SPURIOUS:\n{stack_frame:#?}");
}

/// Route only the validated ISA COM pin. Leave unrelated IOAPIC entries alone.
pub(crate) fn route_uart(irq: u32) -> bool {
    use x2apic::ioapic::{IoApic, IrqFlags, RedirectionTableEntry};
    let Ok(dest @ 0..=254) = u8::try_from(super::hardware_id()) else {
        return false;
    };
    if !matches!(irq, 3 | 4) {
        return false;
    }
    let irq = irq as u8;
    const BASE: u64 = 0xfec0_0000;
    if !super::paging::is_identity_mapped(&(BASE..BASE + 4096)) {
        return false;
    }
    // SAFETY: MADT identifies this IOAPIC and ISA pin. Its register page
    // is writable and identity mapped. Only the BSP programs it.
    unsafe {
        let mut apic = IoApic::new(BASE);
        if apic.max_table_entry() < irq {
            return false;
        }
        let mut entry = RedirectionTableEntry::default();
        entry.set_flags(IrqFlags::MASKED);
        entry.set_vector(InterruptIndex::Serial.vector());
        entry.set_dest(dest);
        apic.set_table_entry(irq, entry);
        apic.enable_irq(irq);
    }
    true
}

extern "x86-interrupt" fn serial_handler(_: InterruptStackFrame) {
    // SAFETY: the local APIC delivered this vector.
    unsafe { serve(|_| crate::console::interrupt()) }
}
