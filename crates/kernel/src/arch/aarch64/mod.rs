//! Single-processor QEMU virt with GICv2.

use uefi::{Status, runtime::ResetType};

use super::CpuId;
use crate::{kernel_main, logln, work};

mod boot;
mod interrupts;
mod pci;

pub(crate) use boot::{early_init, start};
pub use driver_pl011::{Console, EmergencyConsole};
pub use kernel_interrupts::disable_interrupts;

#[derive(Clone, Copy)]
pub struct WakeTarget;

impl WakeTarget {
    pub(crate) fn cpu(self) -> CpuId {
        CpuId::BSP
    }
}

// Only the BSP runs. The executor checks its pending bit before sleeping.
pub fn wake(_: WakeTarget) {}

fn bsp_main(
    mut interrupts: interrupts::Interrupts,
    pci: Option<kernel_devices::pci::PciRoot>,
) -> ! {
    logln!("cpu 0: online (aarch64)");
    work::init(1);
    let clock = kernel_time::Clock::take().expect("only the BSP starts the clock");
    work::run(
        WakeTarget,
        |executor| interrupts.after_poll(executor.is_pending()),
        async move {
            let result = clock
                .serve(async |timer| {
                    #[cfg(debug_assertions)]
                    check_busy_timer().await;
                    kernel_main(timer, pci).await
                })
                .await;
            finish(result)
        },
    )
}

/// Keep work ready across polls. If the GIC is only checked while idle,
/// a task that continually yields could starve every sleeping task.
#[cfg(debug_assertions)]
async fn check_busy_timer() {
    let start = kernel_time::now();
    for _ in 0..1_000_000 {
        embassy_futures::yield_now().await;
        if kernel_time::now() != start {
            logln!("timer: tick while executor busy");
            return;
        }
    }
    panic!("virtual timer stalled while executor busy");
}

fn finish(result: Result<(), crate::Error>) -> ! {
    match result {
        Ok(()) => {
            logln!("wasmos: kernel completed");
            uefi::runtime::reset(ResetType::SHUTDOWN, Status::SUCCESS, None)
        }
        Err(err) => panic!("kernel: {err}"),
    }
}

#[cfg(not(test))]
#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    crate::log::log_panic(format_args!("Kernel panic: {info}\n"));
    uefi::runtime::reset(ResetType::SHUTDOWN, Status::ABORTED, None)
}
