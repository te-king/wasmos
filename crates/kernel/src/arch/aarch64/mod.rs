//! Single-processor QEMU virt with GICv2. Keep the identity mappings and
//! device memory attributes installed by ArmVirtPkg.

use core::{arch::asm, fmt, ptr::NonNull};

use aarch64_cpu::{
    asm::{barrier, wfi},
    generic_timer::{El1VirtualTimer, GenericTimer},
};
use arm_gic::{IntId, InterruptGroup::Group0, gicv2::GicV2};
use arm_pl011_uart::{PL011Registers, Uart, UniqueMmioPointer};
pub use kernel_interrupts::disable_interrupts;
use uefi::{Status, mem::memory_map::MemoryType, runtime::ResetType};

use super::{CpuId, mem, stack};
use crate::{kernel_main, log, logln, work};

pub type Console = Uart<'static>;

// The PL011 driver owns its registers exclusively. If a panic occurs
// inside a log write, skip the diagnostic instead of aliasing the port.
#[derive(Clone, Copy)]
pub struct EmergencyConsole;

impl fmt::Write for EmergencyConsole {
    fn write_str(&mut self, _: &str) -> fmt::Result {
        Err(fmt::Error)
    }
}

#[derive(Clone, Copy)]
pub struct WakeTarget;

// Only the BSP runs. The executor checks its pending bit before sleeping.
pub fn wake(_: WakeTarget) {}

#[uefi::entry]
fn main() -> Status {
    // SAFETY: We have opened no protocols and never use boot services again.
    let map = unsafe { uefi::boot::exit_boot_services(Some(MemoryType::RUNTIME_SERVICES_DATA)) };
    disable_interrupts();

    let uart = NonNull::new(0x0900_0000 as *mut PL011Registers).unwrap();
    // SAFETY: The virt board's first PL011 is identity mapped, initialized
    // by the firmware and exclusively ours after ExitBootServices.
    let console = Uart::new(unsafe { UniqueMmioPointer::new(uart) });
    log::install(console, EmergencyConsole);
    // SAFETY: No conventional pages have been used since ExitBootServices.
    unsafe { mem::install_memory_map(map) };

    let top = stack::leak::<{ stack::KERNEL_SIZE }>();
    // SAFETY: The new, permanent stack is 16-byte aligned for AAPCS64.
    // No arguments or references to the old stack cross this branch.
    unsafe {
        asm!(
            "mov sp, {top}",
            "br {entry}",
            top = in(reg) top.into_ptr(),
            entry = in(reg) run as extern "C" fn() -> !,
            options(noreturn),
        )
    }
}

// The architected virtual timer is PPI 11 (INTID 27) on QEMU virt.
const TIMER: IntId = IntId::ppi(11);

extern "C" fn run() -> ! {
    logln!("cpu 0: online (aarch64)");
    // SAFETY: virt's GICv2 distributor and CPU interface are identity
    // mapped as device memory. Only the BSP runs, with IRQs masked and
    // no firmware interrupt handlers or other drivers accessing the GIC.
    let mut gic = unsafe { GicV2::new(0x0800_0000 as *mut _, 0x0801_0000 as *mut _) };
    gic.enable_all_interrupts(false);
    gic.setup();
    gic.set_interrupt_priority(TIMER, 0x80);
    gic.enable_interrupt(TIMER, true).unwrap();

    // SAFETY: This is the only user of the BSP's virtual timer.
    let mut timer = unsafe { El1VirtualTimer::new() };
    let period = timer.frequency_hz().div_ceil(kernel_time::TICK_HZ as u32);
    timer.countdown_set(period);
    timer.enable(true);

    work::init(1);
    let clock = kernel_time::Clock::take().unwrap();
    let mut executor = work::start(CpuId::BSP, WakeTarget, async move {
        match clock
            .serve(async |timer| kernel_main(timer, None).await)
            .await
        {
            Ok(()) => {
                logln!("wasmos: kernel completed");
                uefi::runtime::reset(ResetType::SHUTDOWN, Status::SUCCESS, None)
            }
            Err(err) => panic!("kernel: {err}"),
        }
    });

    loop {
        executor.poll();
        // IRQs stay masked so we never enter the firmware's vectors. A
        // pending IRQ still wakes WFI. Check the GIC even when a task
        // yielded and the executor has more work ready.
        if !executor.is_pending() {
            barrier::dsb(barrier::SY);
            wfi();
        }
        if let Some(id) = gic.get_and_acknowledge_interrupt(Group0) {
            // SAFETY: We are handling a real, acknowledged GIC interrupt
            // with IRQs masked. The closure ends it exactly once.
            unsafe {
                kernel_interrupts::handle(
                    || gic.end_interrupt(id, Group0),
                    |ctx| {
                        if id == TIMER {
                            timer.countdown_set(period);
                            barrier::isb(barrier::SY);
                            kernel_time::tick(ctx);
                        }
                    },
                )
            }
        }
    }
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    log::log_panic(format_args!("Kernel panic: {info}\n"));
    uefi::runtime::reset(ResetType::SHUTDOWN, Status::ABORTED, None)
}
