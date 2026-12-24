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
//! - `PciRoot`: the right to look for PCI devices, which the boot sequence
//!   makes once, and `PciRoot::interrupt_target`.
//! - `InterruptTarget`, `device_interrupt`: the processor that devices
//!   interrupt, and an interrupt there for one device.
//! - `config_read`, `config_write`: PCI configuration space.
//! - `is_identity_mapped`: whether memory's virtual addresses are its
//!   physical ones, so the kernel and devices agree on them.

#[cfg(target_arch = "x86_64")]
#[path = "x86_64/mod.rs"]
mod imp;

#[cfg(not(target_arch = "x86_64"))]
compile_error!("wasmos only supports x86_64 so far (aarch64 is planned)");

pub use imp::{
    Clock, Console, CpuId, EmergencyConsole, InterruptTarget, PciRoot, WakeTarget, config_read,
    config_write, device_interrupt, disable_interrupts, is_identity_mapped, wait_for_interrupt,
    wake,
};
