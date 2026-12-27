//! QEMU virt hardware handoff. ArmVirtPkg leaves identity mappings and
//! device memory attributes in place after ExitBootServices.

use core::arch::asm;

use aarch64_cpu::generic_timer::El1VirtualTimer;
use arm_gic::{IntId, gicv2::GicV2};
use driver_pl011::{Console, EmergencyConsole};

use super::interrupts::Interrupts;
use crate::{
    boot::BootServices,
    memory::stack,
    platform::{Hardware, Platform},
};

pub(crate) fn start(firmware: BootServices) -> ! {
    firmware.exit(enter)
}

/// # Safety
/// Call once after firmware exit with exclusive access to the selected PL011.
pub(crate) unsafe fn early_init(board: &Hardware) -> (Console, EmergencyConsole) {
    // SAFETY: QEMU virt's firmware initialized and identity mapped this
    // PL011. The caller guarantees exclusive access.
    unsafe { driver_pl011::open(board.pl011.base()) }
}

fn enter(top: stack::Top, platform: &Platform) -> ! {
    // SAFETY: The new, permanent stack is 16-byte aligned for AAPCS64.
    // x0 borrows the board description on the previous stack. That frame
    // stays live, and the kernel never reuses firmware stack pages.
    unsafe {
        asm!(
            "msr spsel, #1",
            "mov sp, {top}",
            "br {entry}",
            top = in(reg) top.into_ptr(),
            entry = in(reg) on_kernel_stack as extern "C" fn(&Platform) -> !,
            in("x0") platform,
            options(noreturn),
        )
    }
}

extern "C" fn on_kernel_stack(platform: &Platform) -> ! {
    // SAFETY: The BSP owns its EL1 stack, IRQs are masked, and ArmVirtPkg
    // enables the FP/SIMD registers used by the UEFI ABI.
    unsafe { super::exception::install() };
    #[cfg(debug_assertions)]
    super::exception::check(super::CpuId::BSP);
    let board = &platform.hardware;
    // SAFETY: virt's GICv2 distributor and CPU interface are identity
    // mapped as device memory. Only the BSP runs, with IRQs masked and
    // no firmware interrupt handlers or other drivers accessing the GIC.
    let gic = unsafe {
        GicV2::new(
            board.gic_distributor.base().as_ptr().cast(),
            board.gic_cpu_interface.base().as_ptr().cast(),
        )
    };
    // SAFETY: This is the only user of the BSP's virtual timer.
    let timer = unsafe { El1VirtualTimer::new() };
    // SAFETY: Trusted QEMU virt firmware identifies the host, BARs and
    // MSI frame. Discovery only supplies a frame for coherent direct DMA.
    // This CPU has sole ownership of the host.
    let (interrupts, pci) = unsafe {
        Interrupts::start(
            gic,
            timer,
            IntId::ppi(board.virtual_timer_ppi),
            platform.ecam,
            board.msi,
        )
    };
    super::bsp_main(
        board.processors.secondaries(super::affinity()),
        interrupts,
        pci,
    )
}
