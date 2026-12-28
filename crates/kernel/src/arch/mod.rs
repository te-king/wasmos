//! Architecture support.
//!
//! Each architecture has its own module, which owns its hardware boot
//! sequence, interrupt handling and the panic handler. The rest of the kernel
//! only uses the interface re-exported here, never an architecture's crates
//! directly, so a new architecture must provide exactly these items:
//!
//! - `start` prepares hardware and switches stacks through `BootServices::exit`.
//! - `early_init` takes over the console with interrupts masked.
//! - `Console`: the serial port type the kernel log writes to.
//! - `EmergencyConsole`: writes to the same port without the log's lock, for
//!   a panic while it's held.
//! - `CpuId`: a processor's logical index, the bootstrap processor being
//!   `CpuId::BSP`, and `CpuId::index`, its position.
//! - `WakeTarget::cpu` identifies the executor's logical CPU. `wake`
//!   makes that processor notice a wake-up even if it's halted.
//! - `disable_interrupts` masks interrupts on this processor.
//!
//! Platforms that can claim PCI functions pass a `PciRoot` to `kernel_main`.

use core::fmt;

mod critical;

#[cfg(all(test, target_arch = "x86_64"))]
#[path = "aarch64/pci/mapping.rs"]
mod arm_pci;

#[cfg(target_arch = "x86_64")]
#[path = "x86_64/mod.rs"]
mod imp;

#[cfg(target_arch = "aarch64")]
#[path = "aarch64/mod.rs"]
mod imp;

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
compile_error!("unsupported kernel architecture");

#[cfg(target_arch = "aarch64")]
pub use imp::{Console, EmergencyConsole};
#[cfg(target_arch = "x86_64")]
pub(crate) use imp::{Uart, route_uart};
pub use imp::{WakeTarget, disable_interrupts, wake};
pub(crate) use imp::{early_init, hardware_id, start};

/// A processor's logical index: the bootstrap processor is 0, and the
/// application processors follow in the order the firmware lists them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CpuId(u32);

impl CpuId {
    pub const BSP: CpuId = CpuId(0);

    /// The `index`th processor the firmware lists, counting the bootstrap
    /// processor as 0.
    pub const fn nth(index: u32) -> Self {
        CpuId(index)
    }

    /// Its position among the processors the firmware lists.
    pub const fn index(self) -> usize {
        self.0 as usize
    }
}

impl fmt::Display for CpuId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[cfg(all(not(test), target_arch = "aarch64"))]
pub(crate) use imp::panic_write;
