use core::fmt::Display;

use kernel_interrupts::TaskContext;
use thiserror::Error;
use uart_16550::{Uart16550Tty, backend::PioBackend};
use uefi::{Status, entry, runtime::ResetType};
use x86_64::instructions::{hlt, interrupts};

use crate::{executor::Executor, kernel_main, log, logln, timer, work};

mod boot;
mod cpu;
mod emergency;
mod exception;
mod gdt;
mod int;
mod mem;
mod panic;
mod pci;
mod qemu;
mod smp;
mod stack;
mod trampoline;

pub use boot::Clock;
pub use cpu::CpuId;
pub use emergency::EmergencyConsole;
pub use int::{WakeTarget, wake};
pub use kernel_interrupts::{disable_interrupts, wait_for_interrupt};
pub use pci::{
    InterruptTarget, PciRoot, config_read, config_write, device_interrupt, is_identity_mapped,
};

/// The kernel log's serial port: COM1, through port I/O.
pub type Console = Uart16550Tty<PioBackend>;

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
    let (mut clock, pci) = heap.init_cpu().start_clock();
    let local = clock.local();
    // SAFETY: The bootstrap processor has left firmware startup and is
    // running in normal kernel task context.
    let task_context = unsafe { TaskContext::new() };

    if let Ok(startup) = &startup {
        log!("{}", startup.processors);
    }

    finish(Executor::new(WakeTarget::current(local)).block_on(
        &task_context,
        timer::serve(&mut clock, async |timer| {
            startup?.start(local, timer, ap_main).await?;
            kernel_main(timer, pci).await?;
            Ok::<_, KernelError>(())
        }),
    ))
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
    match Executor::new(WakeTarget::current(local)).block_on(&task_context, work::serve(local.id())) {}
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
            qemu::exit_qemu(qemu::QemuExitCode::Success);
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
    qemu::exit_qemu(qemu::QemuExitCode::Failed);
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
