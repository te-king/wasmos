//! Virtio's split virtqueue, with the memory a device can reach owned by
//! whatever can stop the device.
//!
//! A device writes to memory whenever it likes, whatever the borrow checker
//! believes. So a [`Running`] queue owns the device, its rings and every
//! buffer handed to it, and stops the device before freeing any of them. A
//! [`Request`] only borrows the queue, which makes it safe to drop or forget
//! at any point.
//!
//! Nothing here knows how a device is found or driven: that is [`Device`].

#![no_std]

extern crate alloc;

mod dma;
mod queue;
mod running;

pub use dma::{Buffer, Dma, DmaError, Filled};
pub use queue::{Broken, Queue, Rings};
pub use running::{Device, FillError, Request, Running};
