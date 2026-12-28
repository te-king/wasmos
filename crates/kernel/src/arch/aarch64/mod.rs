//! QEMU virt with GICv2 and PSCI via HVC.

use aarch64_cpu::{
    asm::{barrier, sev},
    registers::{MPIDR_EL1, Read},
};
use alloc::vec::Vec;
use uefi::{Status, runtime::ResetType};

use super::CpuId;
#[cfg(debug_assertions)]
use super::critical;
use crate::{kernel_main, logln, work};

mod boot;
mod exception;
mod interrupts;
mod pci;
mod smp;

pub(crate) use boot::{early_init, start};
pub use driver_pl011::{Console, EmergencyConsole};
pub use kernel_interrupts::disable_interrupts;

#[derive(Clone, Copy)]
pub struct WakeTarget {
    cpu: CpuId,
    affinity: u64,
}

impl WakeTarget {
    pub(crate) fn cpu(self) -> CpuId {
        self.cpu
    }
}

pub(crate) use affinity as hardware_id;

pub(crate) fn affinity() -> u64 {
    MPIDR_EL1.get() & crate::platform::AFFINITY
}

// The global critical section reserves zero for the unlocked state.
pub(super) fn cpu_key() -> u64 {
    affinity() + 1
}

// Publish the executor's pending flag before broadcasting the event.
// An event that races the readiness check remains latched until WFE.
// Only the intended executor has work to poll.
pub fn wake(target: WakeTarget) {
    if target.affinity != affinity() {
        barrier::dsb(barrier::ISHST);
        sev();
    }
}

fn bsp_main(
    targets: Vec<u64>,
    interrupts: interrupts::Interrupts,
    pci: Option<kernel_devices::pci::PciRoot>,
) -> ! {
    interrupts.enable();
    logln!("cpu 0: online (aarch64)");
    #[cfg(debug_assertions)]
    critical::check();
    work::init(1 + targets.len());
    let clock = kernel_time::Clock::take().expect("only the BSP starts the clock");
    let smp = !targets.is_empty();
    work::run(
        WakeTarget {
            cpu: CpuId::BSP,
            affinity: affinity(),
        },
        |executor| interrupts::idle(smp, || executor.is_pending()),
        async move {
            let result = clock
                .serve(async |timer| {
                    #[cfg(debug_assertions)]
                    check_busy_timer();
                    let ready = smp::start(&targets, timer).await;
                    kernel_main(timer, pci, ready).await
                })
                .await;
            finish(result)
        },
    )
}

/// Stay inside a single poll. Only an actual timer IRQ can advance
/// the clock here, even if the executor never reaches the idle hook.
#[cfg(debug_assertions)]
fn check_busy_timer() {
    assert!(kernel_interrupts::interrupts_enabled());
    let start = kernel_time::now();
    for _ in 0..10_000_000 {
        core::hint::spin_loop();
        if kernel_time::now() != start {
            logln!("timer: IRQ during a single poll");
            return;
        }
    }
    panic!("virtual timer stalled while executor busy");
}

fn finish(result: Result<crate::run::Completed, crate::Error>) -> ! {
    disable_interrupts();
    match result {
        Ok(completed) => {
            completed.report();
            uefi::runtime::reset(ResetType::SHUTDOWN, Status::SUCCESS, None)
        }
        Err(err) => panic!("kernel: {err}"),
    }
}

#[cfg(not(test))]
#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    crate::log::log_panic(format_args!(
        "Kernel panic: {info}\n{}\n",
        wasmos_abi::boot::FAILED
    ));
    uefi::runtime::reset(ResetType::SHUTDOWN, Status::ABORTED, None)
}

#[cfg(not(test))]
pub(crate) use driver_pl011::panic_write;
