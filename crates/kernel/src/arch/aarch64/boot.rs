//! QEMU virt hardware handoff. ArmVirtPkg leaves identity mappings and
//! device memory attributes in place after ExitBootServices.

use core::{arch::asm, ptr::NonNull};

use aarch64_cpu::generic_timer::El1VirtualTimer;
use arm_gic::gicv2::GicV2;
use driver_pl011::{Console, EmergencyConsole};

use super::interrupts::Interrupts;
use crate::{boot::BootServices, memory::stack};

const PL011: usize = 0x0900_0000;
const GIC_DISTRIBUTOR: usize = 0x0800_0000;
const GIC_CPU_INTERFACE: usize = 0x0801_0000;

pub(crate) fn start(firmware: BootServices) -> ! {
    firmware.exit(enter)
}

/// # Safety
/// Call once after firmware exit with exclusive access to the first PL011.
pub(crate) unsafe fn early_init() -> (Console, EmergencyConsole) {
    let uart = NonNull::new(PL011 as *mut u8).unwrap();
    // SAFETY: QEMU virt's firmware initialized and identity mapped this
    // PL011. The caller guarantees exclusive access.
    unsafe { driver_pl011::open(uart) }
}

fn enter(top: stack::Top) -> ! {
    // SAFETY: The new, permanent stack is 16-byte aligned for AAPCS64.
    // No arguments or references to the old stack cross this branch.
    unsafe {
        asm!(
            "mov sp, {top}",
            "br {entry}",
            top = in(reg) top.into_ptr(),
            entry = in(reg) on_kernel_stack as extern "C" fn() -> !,
            options(noreturn),
        )
    }
}

extern "C" fn on_kernel_stack() -> ! {
    // SAFETY: virt's GICv2 distributor and CPU interface are identity
    // mapped as device memory. Only the BSP runs, with IRQs masked and
    // no firmware interrupt handlers or other drivers accessing the GIC.
    let gic = unsafe { GicV2::new(GIC_DISTRIBUTOR as *mut _, GIC_CPU_INTERFACE as *mut _) };
    // SAFETY: This is the only user of the BSP's virtual timer.
    let timer = unsafe { El1VirtualTimer::new() };
    super::bsp_main(Interrupts::start(gic, timer))
}
