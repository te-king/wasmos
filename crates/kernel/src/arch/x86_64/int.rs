use alloc::boxed::Box;
use core::{
    arch::x86_64::__cpuid,
    sync::atomic::{Ordering, fence},
};

use kernel_interrupts::{
    InterruptController, IrqContext, IrqLine, IrqMutex, IrqSlot, IrqSource, PendingEoi,
};
use spin::LazyLock;
use x2apic::lapic::{LocalApic, LocalApicBuilder, xapic_base};
use x86_64::{
    instructions::port::Port,
    structures::idt::{InterruptDescriptorTable, InterruptStackFrame},
};

use super::{
    cpu::{CpuId, Local},
    exception,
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
            dest,
        }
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

/// First IDT vector reserved for dynamically allocated device interrupts.
const DEVICE_VECTOR_BASE: u8 = 48;
/// Number of device interrupt vectors reserved (`48..64`).
const DEVICE_VECTOR_COUNT: usize = 16;

/// Source bindings and signals used by device interrupt handlers, indexed by
/// `vector - DEVICE_VECTOR_BASE`.
static DEVICE_SLOTS: [IrqSlot<u8>; DEVICE_VECTOR_COUNT] =
    [const { IrqSlot::new() }; DEVICE_VECTOR_COUNT];

/// Bitmap of allocated or retired device vectors (bit `i` corresponds to
/// `DEVICE_VECTOR_BASE + i`).
#[expect(dead_code, reason = "used by device drivers through allocate_irq")]
static DEVICE_VECTORS: IrqMutex<u16> = IrqMutex::new(0);

/// Binds a masked device source to an exclusive interrupt vector.
///
/// The vector is retired on drop if the source cannot prove that all
/// deliveries have drained. A level source must support handler-context
/// masking; unsupported sources cannot implement the required contract.
#[expect(dead_code, reason = "used when device drivers are added")]
pub fn allocate_irq(source: Box<dyn IrqSource<u8>>) -> Option<IrqLine<u8>> {
    let mut mask = DEVICE_VECTORS.lock();
    let free = (!*mask).trailing_zeros() as usize;
    if free >= DEVICE_VECTOR_COUNT {
        return None;
    }
    *mask |= 1 << free;
    drop(mask);
    let vector = DEVICE_VECTOR_BASE + free as u8;
    // SAFETY: The bitmap reserves this vector and slot exclusively. The
    // vector's IDT handler calls this slot, and only release_irq frees it.
    Some(unsafe { IrqLine::new(vector, source, &DEVICE_SLOTS[free], release_irq) })
}

#[expect(dead_code, reason = "used by allocate_irq")]
fn release_irq(vector: u8, drained: bool) {
    if drained {
        let index = usize::from(vector - DEVICE_VECTOR_BASE);
        *DEVICE_VECTORS.lock() &= !(1 << index);
    }
}

/// Generates device interrupt handlers and wires them into `idt`.
macro_rules! device_irq_handlers {
    ($idt:expr, $($index:literal => $name:ident),* $(,)?) => {
        $(
            extern "x86-interrupt" fn $name(_stack_frame: InterruptStackFrame) {
                let vector = DEVICE_VECTOR_BASE + $index;
                // SAFETY: Executing inside this device interrupt handler.
                let ctx = unsafe { IrqContext::enter() };
                // SAFETY: Device vectors are non-spurious LAPIC-delivered
                // interrupts currently in service.
                let eoi = unsafe {
                    PendingEoi::<LapicController>::new(&ctx, &LapicController, vector)
                };
                DEVICE_SLOTS[$index].handle(&ctx, eoi);
            }
            exception::gate(&mut $idt[DEVICE_VECTOR_BASE + $index], $name);
        )*
    }
}

/// Every processor's interrupt table: the exception handlers, the local APIC's
/// interrupts, and the dynamically allocated device interrupt vectors. Its
/// gates name the kernel's code segment and the task state segment's interrupt
/// stacks, so a processor may only load it once it has its own descriptor table
/// (see `boot::Heap::init_cpu`).
pub static INTERRUPT_TABLE: LazyLock<InterruptDescriptorTable> = LazyLock::new(|| {
    let mut idt = exception::table();
    exception::gate(&mut idt[InterruptIndex::Timer.vector()], timer_handler);
    exception::gate(&mut idt[InterruptIndex::Error.vector()], error_handler);
    exception::gate(
        &mut idt[InterruptIndex::Spurious.vector()],
        spurious_handler,
    );
    exception::gate(&mut idt[InterruptIndex::Wake.vector()], wake_handler);
    device_irq_handlers!(
        idt,
        0 => device_irq_0,
        1 => device_irq_1,
        2 => device_irq_2,
        3 => device_irq_3,
        4 => device_irq_4,
        5 => device_irq_5,
        6 => device_irq_6,
        7 => device_irq_7,
        8 => device_irq_8,
        9 => device_irq_9,
        10 => device_irq_10,
        11 => device_irq_11,
        12 => device_irq_12,
        13 => device_irq_13,
        14 => device_irq_14,
        15 => device_irq_15,
    );
    idt
});

/// Local APIC controller implementation for [`kernel_interrupts::PendingEoi`].
struct LapicController;

impl InterruptController for LapicController {
    type Line = u8;
    type Destination = IpiDestination;

    unsafe fn end_of_interrupt(&self, _line: Self::Line) {
        // SAFETY: Handlers only run once the interrupt table is loaded, which
        // `init_cpu` does after `cpu::init`.
        let local = unsafe { Local::assume() };
        // SAFETY: Caller guarantees `line` is an in-service, non-spurious
        // interrupt delivered by the local APIC.
        local.with_lapic(|lapic| unsafe { lapic.end_of_interrupt() });
    }
}

extern "x86-interrupt" fn timer_handler(_stack_frame: InterruptStackFrame) {
    // SAFETY: Executing inside the timer interrupt handler.
    let ctx = unsafe { IrqContext::enter() };
    // SAFETY: Timer is a non-spurious LAPIC interrupt in service.
    let eoi = unsafe {
        PendingEoi::<LapicController>::new(&ctx, &LapicController, InterruptIndex::Timer.vector())
    };
    crate::timer::tick(&ctx);
    eoi.complete();
}

extern "x86-interrupt" fn error_handler(stack_frame: InterruptStackFrame) {
    // SAFETY: Executing inside the error interrupt handler.
    let ctx = unsafe { IrqContext::enter() };
    // SAFETY: Error is a non-spurious LAPIC interrupt in service.
    let eoi = unsafe {
        PendingEoi::<LapicController>::new(&ctx, &LapicController, InterruptIndex::Error.vector())
    };
    logln!("ERROR:\n{stack_frame:#?}");
    eoi.complete();
}

extern "x86-interrupt" fn wake_handler(_stack_frame: InterruptStackFrame) {
    // SAFETY: Executing inside the wake interrupt handler.
    let ctx = unsafe { IrqContext::enter() };
    // SAFETY: Wake is a non-spurious LAPIC IPI in service.
    let eoi = unsafe {
        PendingEoi::<LapicController>::new(&ctx, &LapicController, InterruptIndex::Wake.vector())
    };
    // Nothing else to do: returning from the interrupt ends the halt, and
    // the executor then checks what woke it.
    eoi.complete();
}

extern "x86-interrupt" fn spurious_handler(stack_frame: InterruptStackFrame) {
    // No end-of-interrupt: a spurious interrupt isn't marked in service, so
    // an EOI here would retire some other interrupt instead.
    logln!("SPURIOUS:\n{stack_frame:#?}");
}
