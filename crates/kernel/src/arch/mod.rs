//! Architecture support.
//!
//! Each architecture has its own module, which owns the entry point, the boot
//! sequence, interrupt handling and the panic handler. The rest of the kernel
//! only uses the interface re-exported here, never an architecture's crates
//! directly, so a new architecture must provide exactly these items:
//!
//! - `Console`: the serial port type the kernel log writes to.
//! - `EmergencyConsole`: writes to the same port without the log's lock, for
//!   a panic while it's held.
//! - `CpuId`: a processor's logical index, the bootstrap processor being
//!   `CpuId::BSP`, and `CpuId::index`, its position.
//! - `WakeTarget`, `wake`: the processor an executor runs on, and making it
//!   notice a wake-up even if it's halted.
//! - `disable_interrupts` masks interrupts on this processor.
//!
//! The boot sequence must also implement `kernel_devices::Platform`, and pass
//! `kernel_main` the `PciRoot` made from it.

#[cfg(target_arch = "x86_64")]
#[path = "x86_64/mod.rs"]
mod imp;

#[cfg(not(target_arch = "x86_64"))]
compile_error!("wasmos only supports x86_64 so far (aarch64 is planned)");

pub use imp::{Console, CpuId, EmergencyConsole, WakeTarget, disable_interrupts, wake};
