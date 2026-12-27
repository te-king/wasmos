//! EL1 exceptions on QEMU virt. The BSP installs the table before it
//! unmasks IRQs. PSCI secondaries inherit its VBAR in the trampoline.

use aarch64_cpu::{
    asm::barrier,
    registers::{CurrentEL, ESR_EL1, FAR_EL1, Read, VBAR_EL1, Write},
};
use core::arch::global_asm;

global_asm!(include_str!("vectors.S"), dispatch = sym dispatch);

unsafe extern "C" {
    static arm_vectors: u8;
}

/// # Safety
/// Called on the BSP's permanent EL1 stack with interrupts masked and
/// FP/SIMD enabled. The image and stacks stay mapped for the whole boot.
pub(super) unsafe fn install() {
    assert_eq!(CurrentEL.read(CurrentEL::EL), 1, "expected EL1");
    let base = (&raw const arm_vectors).addr() as u64;
    assert!(base.is_multiple_of(2048), "unaligned EL1 vectors");
    VBAR_EL1.set(base);
    barrier::isb(barrier::SY);
}

/// The only returning paths are an IRQ from this EL and the deliberate
/// debug probe. Never skip a faulting instruction in a real kernel task.
extern "C" fn dispatch(slot: u64, pc: u64, status: u64) -> u64 {
    // Current EL with SP_EL1. Secondary processors keep IRQs masked.
    if slot == 5 {
        super::interrupts::irq();
        return pc;
    }

    let class = ESR_EL1.read_as_enum::<ESR_EL1::EC::Value>(ESR_EL1::EC);
    #[cfg(debug_assertions)]
    if slot == 4
        && matches!(class, Some(ESR_EL1::EC::Value::Brk64))
        && pc == probe as *const () as u64
    {
        // SAFETY: The entry code saved all SIMD and floating-point state.
        // Deliberately overwrite the test registers before returning.
        unsafe {
            core::arch::asm!(
                "movi v0.16b, #0",
                "movi v31.16b, #0",
                out("v0") _, out("v31") _, options(nostack)
            );
        }
        return pc + 4;
    }
    let cpu = super::affinity();
    let kind = match slot % 4 {
        0 => "synchronous exception",
        1 => "unexpected IRQ",
        2 => "FIQ",
        _ => "SError",
    };
    // IRQ and FIQ do not set ESR. FAR can be stale even for an abort
    // when the fault address is marked invalid (ISS.FnV).
    if matches!(slot % 4, 1 | 2) {
        panic!("MPIDR {cpu:#x}: {kind} (vector {slot}) at {pc:#x}, SPSR={status:#x}");
    }
    let esr = ESR_EL1.get();
    use ESR_EL1::EC::Value::{DataAbortCurrentEL, InstrAbortCurrentEL};
    if slot.is_multiple_of(4)
        && matches!(class, Some(DataAbortCurrentEL | InstrAbortCurrentEL))
        && esr & (1 << 10) == 0
    {
        panic!(
            "MPIDR {cpu:#x}: {kind} (vector {slot}) at {pc:#x}, SPSR={status:#x}, ESR={esr:#x} {class:?}, FAR={:#x}",
            FAR_EL1.get()
        );
    }
    panic!(
        "MPIDR {cpu:#x}: {kind} (vector {slot}) at {pc:#x}, SPSR={status:#x}, ESR={esr:#x} {class:?}"
    )
}

/// Only the breakpoint at this exact address may resume. A BRK emitted
/// by the compiler or anywhere else in the kernel remains fatal.
#[cfg(debug_assertions)]
#[unsafe(naked)]
unsafe extern "C" fn probe() {
    core::arch::naked_asm!("brk #0x51", "ret")
}

/// Exercise vector entry and ERET on every CPU before accepting work.
#[cfg(debug_assertions)]
pub(super) fn check(cpu: super::CpuId) {
    let (low, high, integer): (u64, u64, u64);
    // SAFETY: VBAR is installed and the handler recognizes this BRK.
    // The saved PC points at BRK itself, so resumption must advance by four.
    unsafe {
        core::arch::asm!(
            "mov x0, #0x51",
            "movi v0.16b, #0x55",
            "movi v31.16b, #0xaa",
            "bl {probe}",
            "umov {low}, v0.d[0]",
            "umov {high}, v31.d[1]",
            probe = sym probe,
            low = out(reg) low,
            high = out(reg) high,
            out("x0") integer, out("x30") _,
            out("v0") _, out("v31") _,
        );
    }
    assert_eq!(
        (integer, low, high),
        (0x51, 0x5555_5555_5555_5555, 0xaaaa_aaaa_aaaa_aaaa)
    );
    crate::logln!("cpu {cpu}: EL1 exception return passed");
}
