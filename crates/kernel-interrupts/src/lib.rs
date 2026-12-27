//! Cross-platform `no_std` interrupt abstractions.
//!
//! Handlers receive an [`IrqContext`]. Both tasks and handlers can mask
//! local interrupts, lock shared state and raise lock-free signals.

#![no_std]

pub mod arch;
pub mod context;
pub mod critical;
pub mod signal;
pub mod sync;

pub use arch::{disable_interrupts, enable_interrupts, interrupts_enabled};
pub use context::{IrqContext, handle};
pub use critical::without_interrupts;
pub use signal::IrqSignal;
pub use sync::IrqMutex;
