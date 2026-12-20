//! Locks for data that interrupt handlers can reach too.
//!
//! Re-exported from [`kernel_interrupts`].

pub use kernel_interrupts::{IrqMutex, RawIrqMutex};
