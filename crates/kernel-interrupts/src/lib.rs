//! Cross-platform `no_std` interrupt abstractions.
//!
//! This crate encodes interrupt safety in Rust's type system so that
//! critical sections, interrupt-context-only operations, end-of-interrupt
//! (EOI) completion, and lock-free async wakeups are checked at compile time
//! across `x86_64`, `aarch64`, and `riscv64`.

#![no_std]

extern crate alloc;
#[cfg(test)]
extern crate std;

pub mod arch;
pub mod context;
pub mod controller;
pub mod critical;
pub mod line;
pub mod signal;
pub mod sync;

pub use arch::{disable_interrupts, enable_interrupts, interrupts_enabled, wait_for_interrupt};
pub use context::{Context, IrqContext, TaskContext};
pub use controller::{InterruptController, MaskableController, PendingEoi};
pub use critical::{CriticalSection, IrqCell, without_interrupts};
pub use line::{IrqLine, IrqSlot, IrqSource, Trigger};
pub use signal::IrqSignal;
pub use sync::{IrqMutex, RawIrqMutex};
