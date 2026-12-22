//! Cross-platform `no_std` device driver abstractions.
//!
//! This crate encodes hardware ownership and driver invariants in Rust's type
//! system so that MMIO aliasing, invalid register operations, CPU/DMA data
//! races, cancellation-induced DMA use-after-free, and out-of-order device
//! initialisation are prevented at compile time.

#![no_std]

pub mod delay;
pub mod dma;
pub mod lifecycle;
pub mod mmio;

pub use delay::Delay;
pub use dma::{DmaAddr, DmaAllocator, DmaBuf, DmaError, InFlightDma};
pub use kernel_interrupts::{IrqLine, IrqSource, MaskableController, Trigger};
pub use lifecycle::{Configured, Device, DeviceState, Ready, Reset};
pub use mmio::{MmioError, MmioRegion, MmioValue, Ro, Rw, W1c, Wo};
