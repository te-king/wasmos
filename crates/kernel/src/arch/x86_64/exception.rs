//! Processor exceptions. Only breakpoints return to the interrupted code.

use core::fmt;
use x86_64::{
    registers::control::Cr2,
    structures::idt::{
        Entry, ExceptionVector, InterruptDescriptorTable, InterruptStackFrame, PageFaultErrorCode,
    },
};

use super::{cpu::Local, gdt::InterruptStack};
use crate::logln;

pub(super) fn table() -> InterruptDescriptorTable {
    let mut idt = InterruptDescriptorTable::new();
    x86_64::set_general_handler!(&mut idt, dispatch, 0..32);
    // The macro also installs the obsolete coprocessor segment overrun.
    idt[9] = Entry::missing();

    // Replace the three gates that require a stack switch. Setting a handler
    // resets its options, so assign the IST slots last.
    // SAFETY: Each non-nesting exception has its own stack in every CPU's TSS.
    unsafe {
        idt.double_fault
            .set_handler_fn(double_fault)
            .set_stack_index(InterruptStack::DoubleFault.index());
        idt.non_maskable_interrupt
            .set_handler_fn(nmi)
            .set_stack_index(InterruptStack::NonMaskable.index());
        idt.machine_check
            .set_handler_fn(machine_check)
            .set_stack_index(InterruptStack::MachineCheck.index());
    }
    idt
}

extern "x86-interrupt" fn double_fault(frame: InterruptStackFrame, _: u64) -> ! {
    // A stack overflow can fault again while delivering the first page fault.
    let address = Cr2::read_raw();
    fatal(
        "double fault",
        frame,
        format_args!(", last page fault at {address:#x}"),
    )
}

extern "x86-interrupt" fn nmi(frame: InterruptStackFrame) {
    fatal("non-maskable interrupt", frame, format_args!(""))
}

extern "x86-interrupt" fn machine_check(frame: InterruptStackFrame) -> ! {
    fatal("machine check", frame, format_args!(""))
}

fn dispatch(frame: InterruptStackFrame, vector: u8, code: Option<u64>) {
    use ExceptionVector::*;

    let name = match ExceptionVector::try_from(vector) {
        Ok(Breakpoint) => {
            logln!("EXCEPTION: BREAKPOINT\n{frame:#?}");
            return;
        }
        Ok(Page) => {
            let address = Cr2::read_raw();
            let flags = PageFaultErrorCode::from_bits_retain(code.expect("page fault error code"));
            fatal(
                "page fault",
                frame,
                format_args!(", accessing {address:#x} ({flags:?})"),
            )
        }
        Ok(Division) => "divide error",
        Ok(Debug) => "debug exception",
        Ok(Overflow) => "overflow",
        Ok(BoundRange) => "bound range exceeded",
        Ok(InvalidOpcode) => "invalid opcode",
        Ok(DeviceNotAvailable) => "device not available",
        Ok(InvalidTss) => "invalid TSS",
        Ok(SegmentNotPresent) => "segment not present",
        Ok(Stack) => "stack-segment fault",
        Ok(GeneralProtection) => "general protection fault",
        Ok(X87FloatingPoint) => "x87 floating-point exception",
        Ok(AlignmentCheck) => "alignment check",
        Ok(SimdFloatingPoint) => "SIMD floating-point exception",
        Ok(Virtualization) => "virtualization exception",
        Ok(ControlProtection) => "control protection exception",
        Ok(HypervisorInjection) => "hypervisor injection exception",
        Ok(VmmCommunication) => "VMM communication exception",
        Ok(Security) => "security exception",
        _ => fatal(
            "unexpected exception",
            frame,
            format_args!(", vector {vector}"),
        ),
    };
    match code {
        Some(code) => fatal(name, frame, format_args!(", error code {code:#x}")),
        None => fatal(name, frame, format_args!("")),
    }
}

fn fatal(name: &str, frame: InterruptStackFrame, detail: fmt::Arguments<'_>) -> ! {
    // SAFETY: Every CPU installs its local block before loading the IDT.
    let id = unsafe { Local::assume() }.id();
    let rip = frame.instruction_pointer.as_u64();
    panic!("cpu {id}: {name} at {rip:#x}{detail}\n{frame:#?}")
}

#[test]
fn exception_gates_use_the_current_code_segment_and_only_three_ist_slots() {
    use x86_64::registers::segmentation::{CS, Segment};

    // Inspect the hardware encoding without loading the table. Entry options
    // are private, and the IDT index operator rejects error-code vectors.
    // SAFETY: The repr(C) IDT contains 256 fully initialized 16-byte gates
    // with no padding. All bit patterns are valid u16 values.
    let gates: [[u16; 8]; 256] = unsafe { core::mem::transmute(table()) };
    for (vector, gate) in gates.iter().enumerate() {
        let present = matches!(vector, 0..=8 | 10..=14 | 16..=21 | 28..=30);
        assert_eq!(gate[2] & 0x8000 != 0, present, "vector {vector}");
        if present {
            assert_eq!(gate[1], CS::get_reg().0, "vector {vector}");
            // Hardware numbers IST slots from one. Zero keeps the current stack.
            let ist = match vector {
                8 => 1,
                2 => 2,
                18 => 3,
                _ => 0,
            };
            assert_eq!(gate[2], 0x8e00 | ist, "vector {vector}");
        }
    }
}
