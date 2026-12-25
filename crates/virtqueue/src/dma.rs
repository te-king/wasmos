//! Memory that a device can reach.

use alloc::alloc::{alloc_zeroed, dealloc, handle_alloc_error};
use core::{alloc::Layout, fmt, ptr::NonNull, slice};

use thiserror::Error;

/// The ability to allocate memory that devices can reach.
#[derive(Clone, Copy)]
pub struct Dma {
    bus_address: fn(*const u8, usize) -> Option<u64>,
}

/// Why memory couldn't be allocated for a device.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum DmaError {
    #[error("a buffer must hold between 1 byte and 4 GiB")]
    Length,
    #[error("devices can't reach the allocated memory")]
    Unreachable,
}

impl Dma {
    /// Allocates from the global allocator, using `bus_address` to find
    /// where devices see a block of memory, if they see all of it.
    ///
    /// # Safety
    /// The addresses `bus_address` returns must reach exactly that memory,
    /// contiguously and coherently with the processors' caches, for as long
    /// as it's allocated.
    pub const unsafe fn new(bus_address: fn(*const u8, usize) -> Option<u64>) -> Self {
        Dma { bus_address }
    }

    /// A zeroed buffer of `len` bytes.
    pub fn buffer(self, len: usize) -> Result<Buffer, DmaError> {
        u32::try_from(len).map_err(|_| DmaError::Length)?;
        let layout = Layout::array::<u8>(len).map_err(|_| DmaError::Length)?;
        self.allocate(layout).map(|(region, _)| Buffer(region))
    }

    /// A zeroed region of `layout`, which must not be empty.
    pub(crate) fn allocate(self, layout: Layout) -> Result<(Region, u64), DmaError> {
        if layout.size() == 0 {
            return Err(DmaError::Length);
        }
        // SAFETY: `layout` isn't zero-sized.
        let start = NonNull::new(unsafe { alloc_zeroed(layout) })
            .unwrap_or_else(|| handle_alloc_error(layout));
        // Made before the address is checked, so it's freed if that fails.
        let region = Region { start, layout };
        let address = self.address(&region).ok_or(DmaError::Unreachable)?;
        Ok((region, address))
    }

    /// Translate the entire allocation for this device, regardless of
    /// which device originally allocated it.
    pub(crate) fn address(self, region: &Region) -> Option<u64> {
        (self.bus_address)(region.start.as_ptr(), region.len())
    }
}

/// An allocation whose bus address depends on the receiving device.
pub(crate) struct Region {
    start: NonNull<u8>,
    layout: Layout,
}

// SAFETY: It owns its allocation, like a `Box<[u8]>`.
unsafe impl Send for Region {}
// SAFETY: As above: a shared `Region` gives no access of its own.
unsafe impl Sync for Region {}

impl Region {
    pub(crate) fn start(&self) -> NonNull<u8> {
        self.start
    }

    pub(crate) fn len(&self) -> usize {
        self.layout.size()
    }
}

impl Drop for Region {
    fn drop(&mut self) {
        // SAFETY: Allocated by `Dma::allocate` with this layout.
        unsafe { dealloc(self.start.as_ptr(), self.layout) };
    }
}

/// Memory for a device to fill. While a device has it, the queue owns it, so
/// holding one means no device is writing to it.
pub struct Buffer(Region);

impl Buffer {
    pub fn bytes(&self) -> &[u8] {
        // SAFETY: The region is initialised (it was zeroed), and no device
        // has it while the caller does.
        unsafe { slice::from_raw_parts(self.0.start().as_ptr(), self.0.len()) }
    }

    pub(crate) fn region(&self) -> &Region {
        &self.0
    }
}

impl fmt::Debug for Buffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Buffer({} bytes)", self.0.len())
    }
}

/// A buffer a device has finished with, and how much of it the device wrote.
#[derive(Debug)]
pub struct Filled {
    buffer: Buffer,
    len: usize,
}

impl Filled {
    /// `len` must be at most the buffer's length.
    pub(crate) fn new(buffer: Buffer, len: usize) -> Self {
        Filled { buffer, len }
    }

    /// The bytes the device wrote.
    pub fn bytes(&self) -> &[u8] {
        &self.buffer.bytes()[..self.len]
    }

    /// The whole buffer, to use again.
    pub fn into_buffer(self) -> Buffer {
        self.buffer
    }
}
