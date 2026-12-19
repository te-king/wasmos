//! Locks for data that interrupt handlers can reach too.
//!
//! Re-exported from [`interrupts`].

pub use interrupts::{IrqMutex, RawIrqMutex};
