//! Affine MMIO regions and typed register accessors.
//!
//! [`MmioRegion`] is a non-`Copy` capability token granting exclusive access to
//! a mapped register block. Registers are accessed through typed wrappers
//! ([`Ro`], [`Wo`], [`Rw`], [`W1c`]) so invalid operations—such as reading a
//! write-only doorbell or performing read-modify-write on a write-one-to-clear
//! status register—fail to compile.

use core::{
    marker::PhantomData,
    mem::{align_of, size_of},
    ptr::{NonNull, read_volatile, write_volatile},
};

use thiserror::Error;

mod sealed {
    pub trait Sealed {}
}

/// Native integer widths that can be read and written atomically via volatile
/// MMIO operations.
pub trait MmioValue: Copy + sealed::Sealed {}

impl sealed::Sealed for u8 {}
impl MmioValue for u8 {}

impl sealed::Sealed for u16 {}
impl MmioValue for u16 {}

impl sealed::Sealed for u32 {}
impl MmioValue for u32 {}

#[cfg(target_pointer_width = "64")]
impl sealed::Sealed for u64 {}
#[cfg(target_pointer_width = "64")]
impl MmioValue for u64 {}

/// Why an MMIO register lookup or region split failed.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Error)]
pub enum MmioError {
    /// The register access extends past the end of the [`MmioRegion`].
    #[error(
        "mmio access at offset {offset:#x} (size {size}) exceeds region length {region_len:#x}"
    )]
    OutOfBounds {
        offset: usize,
        size: usize,
        region_len: usize,
    },
    /// The resulting register address is not aligned to the value's natural
    /// alignment.
    #[error("mmio address {address:#x} is not aligned to {align} bytes")]
    Misaligned { address: usize, align: usize },
    /// A region split point lies past the end of the [`MmioRegion`].
    #[error("mmio split offset {offset:#x} exceeds region length {region_len:#x}")]
    SplitOutOfBounds { offset: usize, region_len: usize },
}

/// Exclusive ownership of a mapped memory-mapped I/O region.
///
/// Being non-`Copy` and non-`Clone`, an `MmioRegion` ensures that only one
/// driver owns a device's register space. Use [`split_at`](Self::split_at) to
/// partition a region into disjoint owned sub-regions (for example, separate
/// common-config, notify, and ISR blocks within a single PCI BAR).
pub struct MmioRegion {
    base: NonNull<u8>,
    len: usize,
}

// SAFETY: `MmioRegion` holds exclusive ownership of its mapped MMIO range, so
// transferring it to a driver running on another processor cannot create
// unsynchronised aliasing.
unsafe impl Send for MmioRegion {}

impl MmioRegion {
    /// Creates an [`MmioRegion`] over `[base, base + len)`.
    ///
    /// # Safety
    /// The caller must guarantee that `[base, base + len)` is validly mapped
    /// for volatile MMIO access, remains mapped for the lifetime of this
    /// `MmioRegion`, does not wrap the address space, and is not aliased by
    /// any other `MmioRegion` or reference. Its one-past address may wrap.
    #[inline]
    pub const unsafe fn new(base: NonNull<u8>, len: usize) -> Self {
        Self { base, len }
    }

    /// Length of this region in bytes.
    #[inline]
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Whether this region has zero length.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Base virtual address of this region.
    #[inline]
    pub fn base(&self) -> usize {
        self.base.as_ptr() as usize
    }

    /// Splits this region at `offset` into two disjoint owned regions:
    /// `[0, offset)` and `[offset, len)`.
    pub fn split_at(self, offset: usize) -> Result<(Self, Self), MmioError> {
        if offset > self.len {
            return Err(MmioError::SplitOutOfBounds {
                offset,
                region_len: self.len,
            });
        }
        let right_base = NonNull::new(self.base.as_ptr().wrapping_add(offset)).unwrap_or(self.base);
        let left = Self {
            base: self.base,
            len: offset,
        };
        let right = Self {
            base: right_base,
            len: self.len - offset,
        };
        Ok((left, right))
    }

    /// Returns a read-only register view at `offset`.
    pub fn ro<T: MmioValue>(&self, offset: usize) -> Result<Ro<'_, T>, MmioError> {
        let ptr = self.register_ptr::<T>(offset)?;
        Ok(Ro {
            ptr,
            _region: PhantomData,
        })
    }

    /// Returns a write-only register view at `offset`.
    pub fn wo<T: MmioValue>(&mut self, offset: usize) -> Result<Wo<'_, T>, MmioError> {
        let ptr = self.register_ptr::<T>(offset)?;
        Ok(Wo {
            ptr,
            _region: PhantomData,
        })
    }

    /// Returns a read-write register view at `offset`.
    pub fn rw<T: MmioValue>(&mut self, offset: usize) -> Result<Rw<'_, T>, MmioError> {
        let ptr = self.register_ptr::<T>(offset)?;
        Ok(Rw {
            ptr,
            _region: PhantomData,
        })
    }

    /// Returns a write-one-to-clear status register view at `offset`.
    pub fn w1c<T: MmioValue>(&mut self, offset: usize) -> Result<W1c<'_, T>, MmioError> {
        let ptr = self.register_ptr::<T>(offset)?;
        Ok(W1c {
            ptr,
            _region: PhantomData,
        })
    }

    fn register_ptr<T: MmioValue>(&self, offset: usize) -> Result<*mut T, MmioError> {
        let size = size_of::<T>();
        let align = align_of::<T>();
        let end = offset.checked_add(size).ok_or(MmioError::OutOfBounds {
            offset,
            size,
            region_len: self.len,
        })?;
        if end > self.len {
            return Err(MmioError::OutOfBounds {
                offset,
                size,
                region_len: self.len,
            });
        }
        let raw = self.base.as_ptr().wrapping_add(offset);
        let address = raw as usize;
        if !address.is_multiple_of(align) {
            return Err(MmioError::Misaligned { address, align });
        }
        Ok(raw.cast::<T>())
    }
}

/// A read-only MMIO register of width `T`.
pub struct Ro<'a, T: MmioValue> {
    ptr: *const T,
    _region: PhantomData<&'a MmioRegion>,
}

impl<T: MmioValue> Ro<'_, T> {
    /// Reads the register with a volatile load.
    ///
    /// # Safety
    /// The register must support this access width and reading it, including
    /// any device side effects, must not violate memory safety.
    #[inline]
    pub unsafe fn read(&self) -> T {
        // SAFETY: `MmioRegion::register_ptr` verified bounds and alignment,
        // and the borrow `'a` keeps the region alive.
        unsafe { read_volatile(self.ptr) }
    }
}

/// A write-only MMIO register of width `T` (e.g. a doorbell or command register).
///
/// ```compile_fail
/// use kernel_devices::Wo;
/// fn write(reg: &mut Wo<'_, u32>) {
///     reg.write(1);
/// }
/// ```
pub struct Wo<'a, T: MmioValue> {
    ptr: *mut T,
    _region: PhantomData<&'a mut MmioRegion>,
}

impl<T: MmioValue> Wo<'_, T> {
    /// Writes `value` to the register with a volatile store.
    ///
    /// # Safety
    /// The register must support this access width and writing `value`,
    /// including any device side effects, must not violate memory safety.
    #[inline]
    pub unsafe fn write(&mut self, value: T) {
        // SAFETY: `MmioRegion::register_ptr` verified bounds and alignment,
        // and the exclusive borrow `'a` prevents aliasing.
        unsafe { write_volatile(self.ptr, value) }
    }
}

/// A read-write MMIO register of width `T`.
pub struct Rw<'a, T: MmioValue> {
    ptr: *mut T,
    _region: PhantomData<&'a mut MmioRegion>,
}

impl<T: MmioValue> Rw<'_, T> {
    /// Reads the register with a volatile load.
    ///
    /// # Safety
    /// The register must support this access width and reading it, including
    /// any device side effects, must not violate memory safety.
    #[inline]
    pub unsafe fn read(&self) -> T {
        // SAFETY: `MmioRegion::register_ptr` verified bounds and alignment,
        // and the borrow `'a` keeps the region alive.
        unsafe { read_volatile(self.ptr) }
    }

    /// Writes `value` to the register with a volatile store.
    ///
    /// # Safety
    /// The register must support this access width and writing `value`,
    /// including any device side effects, must not violate memory safety.
    #[inline]
    pub unsafe fn write(&mut self, value: T) {
        // SAFETY: `MmioRegion::register_ptr` verified bounds and alignment,
        // and the exclusive borrow `'a` prevents aliasing.
        unsafe { write_volatile(self.ptr, value) }
    }

    /// Performs a read-modify-write, returning the newly written value.
    ///
    /// # Safety
    /// Both the read and resulting write must satisfy their safety contracts.
    #[inline]
    pub unsafe fn modify(&mut self, f: impl FnOnce(T) -> T) -> T {
        // SAFETY: The caller guarantees both accesses are safe.
        let next = f(unsafe { self.read() });
        // SAFETY: The caller guarantees both accesses are safe.
        unsafe { self.write(next) };
        next
    }
}

/// A write-one-to-clear MMIO register of width `T` (e.g. an interrupt status
/// register).
///
/// Deliberately omits `modify` so callers cannot accidentally perform a
/// read-modify-write that clears unrelated pending bits.
pub struct W1c<'a, T: MmioValue> {
    ptr: *mut T,
    _region: PhantomData<&'a mut MmioRegion>,
}

impl<T: MmioValue> W1c<'_, T> {
    /// Reads the currently set status bits.
    ///
    /// # Safety
    /// The register must support this access width and reading it, including
    /// any device side effects, must not violate memory safety.
    #[inline]
    pub unsafe fn read(&self) -> T {
        // SAFETY: `MmioRegion::register_ptr` verified bounds and alignment,
        // and the borrow `'a` keeps the region alive.
        unsafe { read_volatile(self.ptr) }
    }

    /// Clears the specified `bits` by writing them directly to the register.
    ///
    /// # Safety
    /// The register must support this access width and writing `bits`,
    /// including any device side effects, must not violate memory safety.
    #[inline]
    pub unsafe fn clear(&mut self, bits: T) {
        // SAFETY: `MmioRegion::register_ptr` verified bounds and alignment,
        // and the exclusive borrow `'a` prevents aliasing.
        unsafe { write_volatile(self.ptr, bits) }
    }

    /// Reads the currently pending bits, writes those exact bits back to clear
    /// only what was observed, and returns them.
    ///
    /// # Safety
    /// Both the read and resulting write must satisfy their safety contracts.
    #[inline]
    pub unsafe fn take_pending(&mut self) -> T {
        // SAFETY: The caller guarantees both accesses are safe.
        let pending = unsafe { self.read() };
        // SAFETY: The caller guarantees both accesses are safe.
        unsafe { self.clear(pending) };
        pending
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_and_access_registers() {
        let mut words = [0u32; 2];
        // SAFETY: The array is exclusively borrowed for the region's lifetime.
        let region = unsafe {
            MmioRegion::new(
                NonNull::new(words.as_mut_ptr().cast()).unwrap(),
                size_of_val(&words),
            )
        };
        let (mut left, right) = region.split_at(size_of::<u32>()).unwrap();
        assert!(matches!(
            left.ro::<u32>(size_of::<u32>()),
            Err(MmioError::OutOfBounds { .. })
        ));
        // SAFETY: The register is an ordinary u32 in the exclusively owned array.
        unsafe {
            left.rw::<u32>(0).unwrap().write(7);
            assert_eq!(left.ro::<u32>(0).unwrap().read(), 7);
        }
        let (_, empty) = right.split_at(size_of::<u32>()).unwrap();
        assert!(empty.is_empty());
        assert!(matches!(
            empty.ro::<u8>(0),
            Err(MmioError::OutOfBounds { .. })
        ));
    }
}
