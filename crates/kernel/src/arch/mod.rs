//! Architecture support.
//!
//! Each architecture has its own module, which owns the entry point, the boot
//! sequence, interrupt handling and the panic handler. The rest of the kernel
//! only uses the interface re-exported here, never an architecture's crates
//! directly, so a new architecture must provide exactly these items:
//!
//! - `Console`: the serial port type the kernel log writes to.
//! - `Clock`: proof that the kernel's clock is running, so `timer::tick`
//!   is being called. Only the boot sequence can make one.
//! - `CpuId`: a processor's logical index, the bootstrap processor being
//!   `CpuId::BSP`, and `CpuId::index`, its position.
//! - `WakeTarget`, `wake`: the processor an executor runs on, and making it
//!   notice a wake-up even if it's halted.
//! - `interrupts_enabled`, `enable_interrupts`, `disable_interrupts`: this
//!   processor's interrupt masking, which `sync::IrqMutex` saves and
//!   restores.
//! - `wait_for_interrupt`: the executor's idle loop.
//! - `Dma`: the platform's [`kernel_devices::DmaAllocator`] capability.
//! - `allocate_irq`: binds a masked device source to an exclusive
//!   [`kernel_interrupts::IrqLine`].

#[cfg(target_arch = "x86_64")]
#[path = "x86_64/mod.rs"]
mod imp;

#[cfg(not(target_arch = "x86_64"))]
compile_error!("wasmos only supports x86_64 so far (aarch64 is planned)");

#[expect(unused_imports, reason = "used when device drivers are added")]
pub use imp::allocate_irq;
pub use imp::{
    Clock, Console, CpuId, Dma, WakeTarget, disable_interrupts, wait_for_interrupt, wake,
};
