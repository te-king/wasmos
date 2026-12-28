use core::{convert::Infallible, fmt::Display};

#[cfg(feature = "qemu-exit")]
use driver_qemu_exit::ExitCode;
use thiserror::Error;
use uefi::{Status, runtime::ResetType};
use x86_64::instructions::{hlt, interrupts};

#[cfg(debug_assertions)]
use super::critical;
use crate::{kernel_main, log, work};

mod boot;
mod cpu;
mod exception;
mod gdt;
mod int;
mod panic;
mod pci;
mod smp;
mod stack;
mod trampoline;

pub use driver_uart16550::{Console, EmergencyConsole};
pub use int::{WakeTarget, wake};
pub use kernel_interrupts::disable_interrupts;

pub(crate) use boot::{early_init, start};

// cpu::init installs a unique, nonzero GS base before any critical section.
pub(super) fn cpu_key() -> u64 {
    x86_64::registers::model_specific::GsBase::read().as_u64()
}

/// Where the bootstrap processor goes once it has left the firmware.
fn bsp_main(heap: boot::Heap<boot::Bsp>, startup: Result<smp::Startup, smp::PrepareError>) -> ! {
    let (clock, pci) = heap.init_cpu().start_clock();
    let local = clock.local();

    let startup = match startup {
        Ok(startup) => startup,
        Err(err) => finish(Err(KernelError::Prepare(err))),
    };
    startup.processors.report(|line| crate::logln!("{line}"));
    work::init(startup.processors.len());
    run(local, async move {
        let result = clock
            .service
            .serve(async move |timer| {
                let ready = startup.start(local, timer, ap_main).await?;
                kernel_main(timer, Some(pci), ready)
                    .await
                    .map_err(KernelError::from)
            })
            .await;
        finish(result)
    })
}

/// Why the kernel failed.
#[derive(Debug, Error)]
enum KernelError {
    /// The application processors couldn't be prepared for starting.
    #[error("smp: {0}")]
    Prepare(#[from] smp::PrepareError),
    #[error(transparent)]
    Start(#[from] smp::Timeout),
    #[error(transparent)]
    Kernel(#[from] crate::Error),
}

/// Where each application processor goes once it has entered the kernel.
fn ap_main(heap: boot::Heap<boot::Ap>) -> ! {
    let local = heap.init_cpu().local();
    // Its timer is stopped, so it sleeps until a job comes, with a wake-up.
    run(local, work::serve(local.id()))
}

/// Both entry points reach this loop in normal task context.
fn run(local: cpu::Local, root: impl Future<Output = Infallible> + 'static) -> ! {
    work::run(
        WakeTarget::current(local),
        |executor| {
            // Mask before the final check so a wake cannot be lost between
            // observing an idle executor and halting. STI and HLT stay paired.
            interrupts::disable();
            if executor.is_pending() {
                interrupts::enable();
            } else {
                interrupts::enable_and_hlt();
            }
        },
        root,
    )
}

/// Ends the kernel with its result. This is the only place that decides
/// whether the kernel succeeded.
///
/// Boot services are gone, so there is no firmware left to return to. Under
/// QEMU the debug-exit port ends the emulator. Elsewhere, success powers the
/// machine off and failure halts, leaving the log readable.
fn finish(result: Result<crate::run::Completed, impl Display>) -> ! {
    match result {
        Ok(completed) => {
            completed.report();
            #[cfg(feature = "qemu-exit")]
            // SAFETY: The runner reserves the debug-exit port for this build.
            unsafe {
                ExitCode::Success.exit()
            };
            uefi::runtime::reset(ResetType::SHUTDOWN, Status::SUCCESS, None)
        }
        Err(err) => {
            log::terminal(format_args!(
                "kernel: {err}\n{}\n",
                wasmos_abi::boot::FAILED
            ));
            fail()
        }
    }
}

/// Ends the kernel in failure, once the failure has been logged: under QEMU
/// the debug-exit port ends the emulator, and elsewhere this processor halts.
fn fail() -> ! {
    #[cfg(feature = "qemu-exit")]
    // SAFETY: The runner reserves the debug-exit port for this build.
    unsafe {
        ExitCode::Failed.exit()
    };
    halt()
}

/// Stops this processor for good.
fn halt() -> ! {
    interrupts::disable();
    // An NMI can still wake it.
    loop {
        hlt();
    }
}

/// Hardware identifier available before GS and the heap are installed.
pub(crate) fn hardware_id() -> u64 {
    use core::arch::x86_64::__cpuid;
    if __cpuid(0).eax >= 0xb && __cpuid(0xb).ebx != 0 {
        __cpuid(0xb).edx.into()
    } else {
        (__cpuid(1).ebx >> 24).into()
    }
}

#[cfg(not(test))]
pub(crate) use driver_uart16550::panic_write;
