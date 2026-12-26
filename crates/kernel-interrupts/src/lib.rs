//! Cross-platform `no_std` interrupt abstractions.
//!
//! Context markers distinguish interrupt handlers, tasks and critical
//! sections. Both tasks and handlers can raise lock-free signals.

#![no_std]

pub mod arch;
pub mod context;
pub mod critical;
pub mod signal;
pub mod sync;

pub use arch::{disable_interrupts, enable_interrupts, interrupts_enabled, wait_for_interrupt};
pub use context::{IrqContext, TaskContext, handle};
pub use critical::{CriticalSection, without_interrupts};
pub use signal::IrqSignal;
pub use sync::IrqMutex;
