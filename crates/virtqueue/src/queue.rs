//! The queue's bookkeeping: which buffers the device has, and the rings that
//! pass them back and forth. No waiting and no device access.
//!
//! What the device writes is only trusted once checked: a wrong index or
//! length is [`Broken`], not a wrong memory access.

use alloc::{boxed::Box, vec::Vec};
use core::{
    alloc::{Layout, LayoutError},
    mem,
    sync::atomic::{AtomicU16, Ordering},
    task::{Poll, Waker},
};

use thiserror::Error;
use virtio_spec::virtq::{Avail, Desc, DescF, Used, UsedElem};

use crate::dma::{Buffer, Dma, DmaError, Filled, Region};

/// The largest size a split virtqueue can have.
const MAX_SIZE: u16 = 1 << 15;

/// The device broke the protocol, so nothing else it says can be trusted.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum Broken {
    #[error("the device needs a reset")]
    NeedsReset,
    #[error("the device returned more buffers than it was given")]
    TooMany,
    #[error("the device returned buffer {0}, which it doesn't have")]
    UnknownBuffer(u32),
    #[error("the device wrote {len} bytes into a buffer of {capacity}")]
    TooLong { len: u32, capacity: usize },
}

/// Where a device finds a queue's rings.
pub struct Rings {
    pub size: u16,
    /// The descriptor table.
    pub descriptors: u64,
    /// The available ring, which the device reads.
    pub available: u64,
    /// The used ring, which the device writes.
    pub used: u64,
}

/// Byte offsets from the start of the DMA allocation.
struct Offsets {
    available: usize,
    used: usize,
}

// Both split rings start with flags and a 16-bit index, then the entries.
const RING_INDEX: usize = mem::offset_of!(Avail, idx);
const _: () = assert!(RING_INDEX == mem::offset_of!(Used, idx));
const RING_ENTRIES: usize = RING_INDEX + size_of::<u16>();

fn queue_layout(size: u16) -> Result<(Layout, Offsets), LayoutError> {
    // The split descriptor table requires 16-byte alignment.
    let descriptors = Layout::array::<Desc>(usize::from(size))?.align_to(16)?;
    // Keep space for both trailing event fields even though the driver
    // doesn't negotiate EVENT_IDX or access them.
    let (layout, available) = descriptors.extend(Avail::layout(size, true))?;
    let (layout, used) = layout.extend(Used::layout(size, true))?;
    Ok((layout, Offsets { available, used }))
}

/// What a descriptor is being used for.
enum Slot {
    Free,
    /// The device has the buffer, and a request is waiting for it.
    Waiting(Buffer, Option<Waker>),
    /// The device has the buffer, but its request was dropped.
    Abandoned(Buffer),
    /// The device has finished, but the request hasn't noticed yet.
    Done(Filled),
}

/// When either the device or the caller is done, the other may still
/// own the slot. Return any registered waker for handling outside the lock.
pub(crate) enum Release {
    Free,
    Retained(Option<Waker>),
}

/// A split virtqueue whose requests are single buffers the device fills.
pub struct Queue {
    dma: Dma,
    memory: Region,
    ring_address: u64,
    offsets: Offsets,
    /// One per descriptor, so a slot's index is its descriptor's id.
    slots: Box<[Slot]>,
    /// The number of buffers ever made available, and ever taken back. Both
    /// wrap around, as the rings' own indices do.
    available: u16,
    used: u16,
}

impl Queue {
    /// A queue of `size` descriptors.
    ///
    /// # Panics
    /// If `size` isn't a power of two, or is over 32768.
    pub fn new(dma: Dma, size: u16) -> Result<Self, DmaError> {
        assert!(
            size.is_power_of_two() && size <= MAX_SIZE,
            "invalid virtqueue size {size}"
        );
        let (layout, offsets) = queue_layout(size).map_err(|_| DmaError::Length)?;
        let (memory, ring_address) = dma.allocate(layout)?;
        Ok(Queue {
            dma,
            memory,
            ring_address,
            offsets,
            slots: (0..size).map(|_| Slot::Free).collect::<Vec<_>>().into(),
            available: 0,
            used: 0,
        })
    }

    /// The memory its device can reach.
    pub(crate) fn dma(&self) -> Dma {
        self.dma
    }

    /// Where the device finds the rings.
    pub(crate) fn rings(&self) -> Rings {
        let start = self.ring_address;
        Rings {
            size: self.slots.len() as u16,
            descriptors: start,
            available: start + self.offsets.available as u64,
            used: start + self.offsets.used as u64,
        }
    }

    /// The caller has reserved a free descriptor before taking the lock.
    pub(crate) fn submit(&mut self, buffer: Buffer, address: u64) -> u16 {
        let id = self
            .slots
            .iter()
            .position(|slot| matches!(slot, Slot::Free))
            .expect("a descriptor permit guarantees a free slot");
        let descriptor = Desc {
            addr: address.into(),
            len: (buffer.region().len() as u32).into(),
            flags: DescF::WRITE,
            next: 0u16.into(),
        };
        self.slots[id] = Slot::Waiting(buffer, None);

        let id = id as u16;
        let entry = self.offsets.available
            + RING_ENTRIES
            + self.position(self.available) * size_of::<u16>();
        // SAFETY: Both are in bounds and aligned, by `queue_layout`. The device
        // only reads a free descriptor, or the entry past the index, once
        // the store below makes it available.
        unsafe {
            self.at::<Desc>(usize::from(id) * size_of::<Desc>())
                .write_volatile(descriptor);
            self.at::<u16>(entry).write_volatile(id.to_le());
        }
        self.available = self.available.wrapping_add(1);
        // Release: the device must see the descriptor before the index.
        self.index(self.offsets.available)
            .store(self.available.to_le(), Ordering::Release);
        id
    }

    /// Takes back one buffer the device has finished with, if there is one,
    /// and returns the waker of the request waiting for it, if there is one.
    pub(crate) fn take_used(&mut self) -> Result<Option<Release>, Broken> {
        // Acquire: what the device wrote before the index must be visible.
        let index = u16::from_le(self.index(self.offsets.used).load(Ordering::Acquire));
        match index.wrapping_sub(self.used) {
            0 => return Ok(None),
            count if usize::from(count) > self.slots.len() => return Err(Broken::TooMany),
            _ => {}
        }
        let entry =
            self.offsets.used + RING_ENTRIES + self.position(self.used) * size_of::<UsedElem>();
        // SAFETY: In bounds and aligned, by `queue_layout`. The index says the
        // device has finished writing it.
        let UsedElem { id, len } = unsafe { self.at::<UsedElem>(entry).read_volatile() };
        self.used = self.used.wrapping_add(1);
        self.complete(id.to_ne(), len.to_ne()).map(Some)
    }

    fn complete(&mut self, id: u32, len: u32) -> Result<Release, Broken> {
        let slot = usize::try_from(id)
            .ok()
            .and_then(|id| self.slots.get_mut(id))
            .ok_or(Broken::UnknownBuffer(id))?;
        let (Slot::Waiting(buffer, _) | Slot::Abandoned(buffer)) = &*slot else {
            return Err(Broken::UnknownBuffer(id));
        };
        let capacity = buffer.region().len();
        if len as usize > capacity {
            return Err(Broken::TooLong { len, capacity });
        }
        match mem::replace(slot, Slot::Free) {
            Slot::Waiting(buffer, waker) => {
                *slot = Slot::Done(Filled::new(buffer, len as usize));
                Ok(Release::Retained(waker))
            }
            Slot::Abandoned(_) => Ok(Release::Free),
            _ => unreachable!("validated above"),
        }
    }

    /// Takes the result of the request in descriptor `id`, freeing it, or
    /// leaves `waker` to be woken once there is one.
    pub(crate) fn poll(&mut self, id: u16, waker: &mut Option<Waker>) -> Poll<Filled> {
        let slot = &mut self.slots[usize::from(id)];
        // Return the old waker to the caller to drop outside the lock.
        if let Slot::Waiting(_, waiting) = slot {
            mem::swap(waiting, waker);
            return Poll::Pending;
        }
        match mem::replace(slot, Slot::Free) {
            Slot::Done(filled) => Poll::Ready(filled),
            _ => unreachable!("the request's descriptor isn't its"),
        }
    }

    /// Gives up on the request in descriptor `id`. If the device still has
    /// the buffer, it's kept until the device gives it back.
    pub(crate) fn abandon(&mut self, id: u16) -> Release {
        let slot = &mut self.slots[usize::from(id)];
        match mem::replace(slot, Slot::Free) {
            Slot::Waiting(buffer, waker) => {
                *slot = Slot::Abandoned(buffer);
                Release::Retained(waker)
            }
            Slot::Done(_) => Release::Free,
            _ => unreachable!("only live requests can be abandoned"),
        }
    }

    /// Where a ring's running count falls in the ring.
    fn position(&self, count: u16) -> usize {
        usize::from(count) % self.slots.len()
    }

    /// The index of the ring at offset `ring`, which the device may access
    /// at any time.
    fn index(&self, ring: usize) -> &AtomicU16 {
        // SAFETY: In bounds and aligned, by `queue_layout`, and only ever
        // accessed atomically.
        unsafe { AtomicU16::from_ptr(self.at(ring + RING_INDEX)) }
    }

    /// A pointer `offset` bytes into the queue's memory.
    fn at<T>(&self, offset: usize) -> *mut T {
        debug_assert!(offset + size_of::<T>() <= self.memory.len());
        self.memory.start().as_ptr().wrapping_add(offset).cast()
    }
}

#[test]
fn split_ring_layout_for_every_supported_size() {
    // Independent Virtio wire sizes, including both two-byte event fields.
    for shift in 0..=15 {
        let size = 1u16 << shift;
        let (layout, offsets) = queue_layout(size).unwrap();
        let n = usize::from(size);
        let descriptors = 16 * n;
        let available = 6 + 2 * n;
        let used = 6 + 8 * n;

        assert_eq!(layout.align(), 16);
        assert_eq!(offsets.available, descriptors);
        assert_eq!(offsets.used, (descriptors + available).next_multiple_of(4));
        assert_eq!(layout.size(), offsets.used + used.next_multiple_of(4));
    }
}
