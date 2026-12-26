use core::{convert::Infallible, fmt::Display};

#[cfg(feature = "qemu-exit")]
use driver_qemu_exit::ExitCode;
use kernel_interrupts::TaskContext;
use thiserror::Error;
use uefi::{Status, entry, runtime::ResetType};
use x86_64::instructions::{hlt, interrupts};

use crate::{kernel_main, log, logln, work};

mod boot;
mod cpu;
mod critical;
mod exception;
mod gdt;
mod int;
mod mem;
mod panic;
mod pci;
mod smp;
mod stack;
mod trampoline;

pub use cpu::CpuId;
pub use driver_uart16550::{Console, EmergencyConsole};
pub use int::{WakeTarget, wake};
pub use kernel_interrupts::disable_interrupts;

#[entry]
fn main() -> Status {
    // SAFETY: This is the UEFI entry point, and nothing has used boot
    // services yet.
    let firmware = unsafe { boot::BootServices::start() };
    let startup = smp::prepare(&firmware);
    firmware.exit(move |heap| bsp_main(heap, startup))
}

/// Where the bootstrap processor goes once it has left the firmware.
fn bsp_main(heap: boot::Heap<boot::Bsp>, startup: Result<smp::Startup, smp::PrepareError>) -> ! {
    let (clock, pci) = heap.init_cpu().start_clock();
    let local = clock.local();
    // SAFETY: The bootstrap processor has left firmware startup and is
    // running in normal kernel task context.
    let task_context = unsafe { TaskContext::new() };

    let startup = match startup {
        Ok(startup) => startup,
        Err(err) => finish(Err(KernelError::Prepare(err))),
    };
    log!("{}", startup.processors);
    work::init(startup.processors.iter().count());
    run(local, task_context, async move {
        let result = clock
            .service
            .serve(async move |timer| {
                startup.start(local, timer, ap_main).await?;
                kernel_main(timer, pci).await?;
                Ok::<_, KernelError>(())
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
    // SAFETY: The application processor has completed its startup trampoline
    // and is running in normal kernel task context.
    let task_context = unsafe { TaskContext::new() };
    // Its timer is stopped, so it sleeps until a job comes, with a wake-up.
    run(local, task_context, work::serve(local.id()))
}

/// Both entry points reach this loop in normal task context.
fn run(
    local: cpu::Local,
    context: TaskContext,
    root: impl Future<Output = Infallible> + 'static,
) -> ! {
    let mut executor = work::start(local.id(), WakeTarget::current(local), async move {
        match root.await {}
    });
    loop {
        executor.poll();
        // SAFETY: This processor is in task context and holds no critical
        // section across the wait. Check readiness with interrupts masked.
        unsafe { kernel_interrupts::wait_for_interrupt(&context, || executor.is_pending()) };
    }
}

/// Ends the kernel with its result. This is the only place that decides
/// whether the kernel succeeded.
///
/// Boot services are gone, so there is no firmware left to return to. Under
/// QEMU the debug-exit port ends the emulator. Elsewhere, success powers the
/// machine off and failure halts, leaving the log readable.
fn finish(result: Result<(), impl Display>) -> ! {
    match result {
        Ok(()) => {
            #[cfg(feature = "qemu-exit")]
            // SAFETY: The runner reserves the debug-exit port for this build.
            unsafe {
                ExitCode::Success.exit()
            };
            uefi::runtime::reset(ResetType::SHUTDOWN, Status::SUCCESS, None)
        }
        Err(err) => {
            logln!("kernel: {err}");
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
