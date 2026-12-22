//! Move-based, cancellation-safe DMA buffers.
//!
//! A [`DmaBuf`] is an owned, contiguous buffer with a known device-visible
//! [`DmaAddr`]. Submitting it to hardware consumes the `DmaBuf` via
//! [`DmaBuf::into_in_flight`], returning an [`InFlightDma`] token that forbids
//! CPU slice access until the transfer completes and [`InFlightDma::reclaim`]
//! restores ownership.
//!
//! If an async driver future is cancelled (for example by a timeout) while an
//! [`InFlightDma`] is still live, dropping the token quarantines the memory
//! instead of freeing it, preventing DMA use-after-free.

use core::{
    alloc::Layout,
    mem::ManuallyDrop,
    ptr::NonNull,
    slice,
    sync::atomic::{Ordering, fence},
};

use thiserror::Error;

/// A device-visible (physical or IOMMU) DMA address.
///
/// Kept distinct from CPU virtual addresses and raw pointers so drivers cannot
/// accidentally program a virtual pointer into a hardware descriptor.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
#[repr(transparent)]
pub struct DmaAddr(u64);

impl DmaAddr {
    /// Wraps a raw device-visible address.
    #[inline]
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    /// Returns the raw device-visible address.
    #[inline]
    pub const fn as_u64(self) -> u64 {
        self.0
    }

    /// Adds `offset` bytes, returning `None` on overflow.
    #[inline]
    pub const fn checked_add(self, offset: u64) -> Option<Self> {
        match self.0.checked_add(offset) {
            Some(addr) => Some(Self(addr)),
            None => None,
        }
    }
}

/// Why a DMA buffer allocation failed.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Error)]
pub enum DmaError {
    /// DMA buffers must have a non-zero length.
    #[error("dma buffer length must be non-zero")]
    ZeroSized,
    /// Alignment must be a power of two and compatible with the requested size.
    #[error("invalid dma layout: len={len}, align={align}")]
    InvalidLayout { len: usize, align: usize },
    /// The underlying allocator could not satisfy the request.
    #[error("out of dma memory")]
    OutOfMemory,
    /// The allocation is outside the device's addressable range.
    #[error("dma allocation is outside the device's addressable range")]
    AddressNotAccessible,
}

/// Platform capability for allocating device-accessible DMA memory.
pub trait DmaAllocator {
    /// Allocates a zeroed, contiguous, device-accessible buffer of `len` bytes
    /// aligned to at least `align` bytes.
    fn allocate(&self, len: usize, align: usize) -> Result<DmaBuf, DmaError>;
}

/// Exclusive CPU ownership of a contiguous DMA buffer.
///
/// Non-`Copy` and `Send`: a buffer can be moved between tasks and processors,
/// and moved into an [`InFlightDma`] when handed to hardware.
pub struct DmaBuf {
    ptr: NonNull<u8>,
    addr: DmaAddr,
    layout: Layout,
    dealloc: unsafe fn(NonNull<u8>, Layout),
}

// SAFETY: `DmaBuf` has exclusive ownership of its backing allocation, so
// transferring it between processors is sound.
unsafe impl Send for DmaBuf {}

impl DmaBuf {
    /// Constructs a [`DmaBuf`] from an allocator's raw allocation.
    ///
    /// # Safety
    /// - `ptr` must point to an initialised, exclusively owned allocation of
    ///   `layout.size()` bytes aligned to `layout.align()`.
    /// - `addr` must be the valid device-visible address corresponding to `ptr`
    ///   for the full `layout.size()` bytes.
    /// - The mapping must be cache-coherent for both CPU and device accesses;
    ///   the ownership fences do not perform cache maintenance.
    /// - The device mapping and address reservation must remain valid until
    ///   normal deallocation, and until the device is quiescent if an
    ///   in-flight buffer is quarantined after cancellation.
    /// - `dealloc(ptr, layout)` must be safe to call once when the buffer is
    ///   dropped and no DMA transfer is active.
    #[inline]
    pub const unsafe fn from_raw(
        ptr: NonNull<u8>,
        addr: DmaAddr,
        layout: Layout,
        dealloc: unsafe fn(NonNull<u8>, Layout),
    ) -> Self {
        Self {
            ptr,
            addr,
            layout,
            dealloc,
        }
    }

    /// The device-visible address of the start of this buffer.
    #[inline]
    pub const fn addr(&self) -> DmaAddr {
        self.addr
    }

    /// Length of this buffer in bytes.
    #[inline]
    pub const fn len(&self) -> usize {
        self.layout.size()
    }

    /// Whether this buffer has zero length.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.layout.size() == 0
    }

    /// Views the buffer's bytes from the CPU.
    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        // SAFETY: `ptr` is valid for `layout.size()` initialised bytes and
        // exclusively owned by `self` (not in flight).
        unsafe { slice::from_raw_parts(self.ptr.as_ptr(), self.layout.size()) }
    }

    /// Mutably views the buffer's bytes from the CPU.
    #[inline]
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: `ptr` is valid for `layout.size()` initialised bytes and
        // exclusively owned by `self` (not in flight).
        unsafe { slice::from_raw_parts_mut(self.ptr.as_ptr(), self.layout.size()) }
    }

    /// Transfers ownership of this buffer to hardware for an in-flight DMA
    /// operation.
    ///
    /// Issues a release fence and returns an [`InFlightDma`] that prevents CPU
    /// slice access until reclaimed. The fence does not order DMA or MMIO
    /// accesses; the driver must establish the platform's required device
    /// ordering before notifying the device.
    ///
    /// # Safety
    /// Before notifying the device, the caller must establish platform-
    /// appropriate DMA ordering that makes prior CPU writes visible to it.
    #[inline]
    pub unsafe fn into_in_flight(self) -> InFlightDma {
        fence(Ordering::Release);
        InFlightDma {
            buf: ManuallyDrop::new(self),
        }
    }
}

impl Drop for DmaBuf {
    fn drop(&mut self) {
        // SAFETY: `self` is owned by the CPU (not in flight) and `from_raw`
        // guarantees `dealloc(ptr, layout)` frees this exact allocation once.
        unsafe { (self.dealloc)(self.ptr, self.layout) };
    }
}

/// Token representing a [`DmaBuf`] currently owned by DMA hardware.
///
/// While in flight, CPU slice access is statically disallowed. Call
/// [`reclaim`](Self::reclaim) once hardware signals completion. Dropping an
/// `InFlightDma` without reclaiming (for example if an async operation is
/// cancelled) intentionally quarantines the allocation rather than freeing it
/// under active hardware.
#[must_use = "reclaim the DMA buffer once hardware completes; dropping it quarantines the memory"]
pub struct InFlightDma {
    buf: ManuallyDrop<DmaBuf>,
}

impl InFlightDma {
    /// Device-visible address to program into hardware descriptors.
    #[inline]
    pub fn addr(&self) -> DmaAddr {
        self.buf.addr()
    }

    /// Length of the in-flight buffer in bytes.
    #[inline]
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    /// Whether the in-flight buffer has zero length.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// Reclaims CPU ownership of the buffer once hardware has finished DMA.
    ///
    /// Issues an acquire fence. It does not order DMA or MMIO accesses; the
    /// caller must establish the platform's required device-to-CPU ordering
    /// before reading the reclaimed buffer.
    ///
    /// # Safety
    /// The caller must guarantee that the device will no longer read from or
    /// write to this buffer (e.g. completion was observed or the device was
    /// reset), and must establish platform-appropriate device-to-CPU ordering
    /// between observing completion and accessing the buffer.
    #[inline]
    pub unsafe fn reclaim(mut self) -> DmaBuf {
        fence(Ordering::Acquire);
        // SAFETY: `self` is immediately forgotten after taking `buf`, so
        // `self.buf` is extracted exactly once and never dropped twice.
        let buf = unsafe { ManuallyDrop::take(&mut self.buf) };
        core::mem::forget(self);
        buf
    }
}

impl Drop for InFlightDma {
    fn drop(&mut self) {
        // Deliberately do not drop `self.buf`: hardware may still be writing to
        // this memory after an async cancellation, so quarantining (leaking) it
        // preserves memory safety.
    }
}
